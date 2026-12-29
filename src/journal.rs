use super::{free_cstring, usec_from_duration, Result};
use crate::ffi::const_iovec;
use crate::ffi::journal as ffi;
use crate::ffi_result_with_context as ffi_result;
use crate::id128::Id128;
use crate::{CStrArgument, Error};
use foreign_types::{foreign_type, ForeignType, ForeignTypeRef};
use libc::{c_char, c_int, size_t};
use log::{self, Level, Log, Record, SetLoggerError};
use memchr::memchr;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::convert::TryInto;
use std::io::ErrorKind::InvalidData;
use std::mem::MaybeUninit;
use std::os::raw::c_void;
use std::os::unix::io::{AsFd, AsRawFd, BorrowedFd};
use std::{fmt, io, ptr, result, slice, time};

fn collect_and_send<'a>(args: impl Iterator<Item = &'a str>) -> Result<()> {
    let iovecs: Vec<const_iovec> = args
        // SAFETY: the fields borrow caller-owned strings that outlive this synchronous call.
        // sd_journal_sendv neither modifies the fields nor retains their pointers after returning.
        .map(|x| unsafe { const_iovec::from_str(x) })
        .collect();

    // sd_journal_sendv allocates stack memory for each field, so a large count
    // can overflow the stack. It also passes at least two iovecs per field to
    // the kernel, which accepts at most UIO_MAXIOV.
    let iovecs_len = iovecs
        .len()
        .try_into()
        .ok()
        .filter(|len| *len <= libc::UIO_MAXIOV / 2)
        .ok_or_else(|| {
            Error::from_raw_os_error(libc::EINVAL)
                .with_operation("sd_journal_sendv")
                .with_argument("args")
        })?;

    let result = unsafe { ffi::sd_journal_sendv(iovecs.as_ptr(), iovecs_len) };
    ffi_result(result, "sd_journal_sendv").map(|_| ())
}

/// Send preformatted fields to systemd.
///
/// This is a relatively low-level operation and probably not suitable unless
/// you need precise control over which fields are sent to systemd.
///
/// Returns `Ok(())` when libsystemd reports success, or an error containing its errno on failure.
/// An empty field list or malformed field framing (such as a missing `=`) returns `EINVAL`.
/// Field values may contain newlines or NUL bytes and are passed without trimming whitespace.
///
/// `Ok(())` does not mean the message was necessarily delivered: libsystemd also reports success
/// when the journal socket is absent, and journald can discard messages or fields after accepting
/// them.
pub fn send(args: &[&str]) -> Result<()> {
    collect_and_send(args.iter().copied())
}

/// Send a simple message to systemd-journald.
///
/// Returns `Ok(())` on success, or an `Error` on failure.
/// See [`send`] for the limits of this success indication.
///
/// This submits `PRIORITY` and `MESSAGE` fields using `sd_journal_sendv`.
/// Unlike native `sd_journal_print`, it preserves whitespace and does not validate that `lvl`
/// is in the recommended range `0..=7`.
pub fn print(lvl: u32, s: &str) -> Result<()> {
    send(&[&format!("PRIORITY={lvl}"), &format!("MESSAGE={s}")])
}

enum SyslogLevel {
    // Emerg = 0,
    // Alert = 1,
    // Crit = 2,
    Err = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
    Debug = 7,
}

impl From<log::Level> for SyslogLevel {
    fn from(level: log::Level) -> Self {
        match level {
            Level::Error => SyslogLevel::Err,
            Level::Warn => SyslogLevel::Warning,
            Level::Info => SyslogLevel::Notice,
            Level::Debug => SyslogLevel::Info,
            Level::Trace => SyslogLevel::Debug,
        }
    }
}

/// Record a log entry, with custom priority and location.
///
/// Returns `Ok(())` on success, or an `Error` on failure.
/// See [`send`] for the limits of this success indication.
pub fn log(
    level: usize,
    file: &str,
    line: u32,
    module_path: &str,
    args: &fmt::Arguments<'_>,
) -> Result<()> {
    send(&[
        &format!("PRIORITY={level}"),
        &format!("MESSAGE={args}"),
        &format!("CODE_LINE={line}"),
        &format!("CODE_FILE={file}"),
        &format!("CODE_MODULE={module_path}"),
    ])
}

/// Send a `log::Record` to systemd-journald.
///
/// Returns `Ok(())` on success, or an `Error` on failure.
/// See [`send`] for the limits of this success indication.
/// For custom message formatting, use [`JournalLog::with_formatter`] and
/// [`FormattedJournalLog::log_record`].
pub fn log_record(record: &Record<'_>) -> Result<()> {
    log_record_with_formatter(record, &default_formatter)
}

fn default_formatter(out: &mut dyn fmt::Write, record: &Record<'_>) -> fmt::Result {
    write!(out, "{}", record.args())
}

fn format_record(
    record: &Record<'_>,
    formatter: &impl Fn(&mut dyn fmt::Write, &Record<'_>) -> fmt::Result,
) -> Result<[Option<String>; 6]> {
    let mut message = String::from("MESSAGE=");
    formatter(&mut message, record).map_err(|error| {
        Error::other(error)
            .with_operation("format journal message")
            .with_argument("formatter")
    })?;
    Ok([
        Some(format!(
            "PRIORITY={}",
            SyslogLevel::from(record.level()) as usize
        )),
        Some(message),
        Some(format!("TARGET={}", record.target())),
        record.line().map(|line| format!("CODE_LINE={line}")),
        record.file().map(|file| format!("CODE_FILE={file}")),
        record.module_path().map(|path| format!("CODE_FUNC={path}")),
    ])
}

fn log_record_with_formatter(
    record: &Record<'_>,
    formatter: &impl Fn(&mut dyn fmt::Write, &Record<'_>) -> fmt::Result,
) -> Result<()> {
    let fields = format_record(record, formatter)?;
    collect_and_send(fields.iter().flatten().map(String::as_str))
}

/// Logger implementation over systemd-journald.
///
/// Journal errors are ignored because [`Log::log`] cannot return them. Use [`log_record`]
/// directly when errors need to be handled.
/// Use [`Self::with_formatter`] to customize the message text.
pub struct JournalLog;
impl Log for JournalLog {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        let _ = log_record(record);
    }

    fn flush(&self) {
        // There is no flushing required.
    }
}

static LOGGER: JournalLog = JournalLog;
impl JournalLog {
    /// Install the default logger globally. Set the maximum level separately with
    /// [`log::set_max_level`].
    pub fn init() -> result::Result<(), SetLoggerError> {
        log::set_logger(&LOGGER)
    }

    /// Create a logger with a custom formatter for the journal's `MESSAGE` field.
    ///
    /// The formatter receives the complete record and writes the message value, without a
    /// `MESSAGE=` prefix. The structured priority, target, and available source-location fields
    /// are still sent separately. Newlines, NUL bytes, and whitespace in the message are preserved.
    ///
    /// The formatter can capture state. It must be `Send + Sync`, and must also be `'static`
    /// when the logger is installed globally. Avoid logging through the `log` facade inside
    /// the formatter, since that would call the formatter recursively once installed.
    ///
    /// ```
    /// use systemd::journal::JournalLog;
    ///
    /// JournalLog::with_formatter(|out, record| {
    ///     write!(out, "[{}] {}", record.target(), record.args())
    /// }).install()?;
    /// log::set_max_level(log::LevelFilter::Info);
    /// log::info!(target: "my-service", "ready");
    /// # Ok::<(), log::SetLoggerError>(())
    /// ```
    pub fn with_formatter<F>(formatter: F) -> FormattedJournalLog<F>
    where
        F: Fn(&mut dyn fmt::Write, &Record<'_>) -> fmt::Result + Send + Sync,
    {
        FormattedJournalLog { formatter }
    }
}

/// A journal logger with a custom message formatter, created by [`JournalLog::with_formatter`].
///
/// Only `MESSAGE` is customized; the record's structured fields retain their normal values.
/// Formatting and journal errors are ignored by [`Log::log`], which cannot return errors.
/// Use [`Self::log_record`] to handle them directly.
pub struct FormattedJournalLog<F> {
    formatter: F,
}

impl<F> FormattedJournalLog<F>
where
    F: Fn(&mut dyn fmt::Write, &Record<'_>) -> fmt::Result + Send + Sync,
{
    /// Send a record using this logger's formatter.
    ///
    /// Returns an error of kind [`io::ErrorKind::Other`] containing [`fmt::Error`] if
    /// formatting fails. In that case, no record is submitted. Native journal errors retain
    /// their errno and identify the failed operation. See [`send`] for the limits of success.
    pub fn log_record(&self, record: &Record<'_>) -> Result<()> {
        log_record_with_formatter(record, &self.formatter)
    }

    /// Install this logger globally, returning an error if a logger is already installed.
    ///
    /// This consumes the logger and retains it for the lifetime of the process on success.
    /// Set the maximum level separately with [`log::set_max_level`].
    pub fn install(self) -> result::Result<(), SetLoggerError>
    where
        F: 'static,
    {
        log::set_boxed_logger(Box::new(self))
    }
}

impl<F> Log for FormattedJournalLog<F>
where
    F: Fn(&mut dyn fmt::Write, &Record<'_>) -> fmt::Result + Send + Sync,
{
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        let _ = self.log_record(record);
    }

    fn flush(&self) {
        // There is no flushing required.
    }
}

fn duration_from_usec(usec: u64) -> time::Duration {
    let secs = usec / 1_000_000;
    let sub_usec = (usec % 1_000_000) as u32;
    let sub_nsec = sub_usec * 1000;
    time::Duration::new(secs, sub_nsec)
}

fn system_time_from_realtime_usec(usec: u64) -> time::SystemTime {
    let d = duration_from_usec(usec);
    time::UNIX_EPOCH + d
}

foreign_type! {
    /// A reader for systemd journal.
    ///
    /// Supports read, next, previous, and seek operations.
    ///
    /// Note that the `Journal` is not `Send` nor `Sync`: it cannot be used in any thread other
    /// than the one which creates it.
    pub unsafe type Journal {
        type CType = ffi::sd_journal;
        fn drop = ffi::sd_journal_close;
    }
}

/// A (name, value) pair formatted as a "NAME=value" byte string
///
/// Internally, each journal entry includes a variety of these data entries.
#[derive(Debug, PartialEq, Eq)]
pub struct JournalEntryField<'a> {
    // TODO: this could be a CStr, which might be useful for downstream consumers
    data: &'a [u8],
    eq_offs: usize,
}

impl<'a> JournalEntryField<'a> {
    /// The entire data element
    pub fn data(&self) -> &[u8] {
        self.data
    }

    /// The name (part before the `=`). The `=` is not included
    ///
    /// Note that depending on how this is retrieved, it might be truncated (ie: incomplete), see
    /// `set_data_threshold()` for details.
    pub fn name(&self) -> &[u8] {
        &self.data[..self.eq_offs]
    }

    /// The value, part after the `=`, if present. The `=` is not included.
    ///
    /// Note that depending on how this is retrieved, it might be truncated (ie: incomplete), see
    /// `set_data_threshold()` for details.
    pub fn value(&self) -> Option<&[u8]> {
        if self.eq_offs != self.data.len() {
            Some(&self.data[(self.eq_offs + 1)..])
        } else {
            None
        }
    }
}

impl<'a> From<&'a [u8]> for JournalEntryField<'a> {
    fn from(data: &'a [u8]) -> Self {
        // find the `=`
        let eq_offs = match memchr(b'=', data) {
            Some(v) => v,
            None => data.len(),
        };

        Self { data, eq_offs }
    }
}

/*
impl Iterator for JournalEntry<'a> {
    type Item = Result<JournalEntryEntry<'a>>;

    pub fn next(&mut self) -> Option<Self::Item> {
        let r = crate::ffi_result(unsafe { ffi::sd_journal_enumerate_data(
            self.as_ptr(),
            &mut data,
            &mut sz)});

        let v = match r {
            Err(e) => return Some(Err(e)),
            Ok(v) => v,
        };

        if v == 0 {
            return None;
        }

        // WARNING: slice is only valid until next call to one of `sd_journal_enumerate_data`,
        // `sd_journal_get_data`, or `sd_journal_enumerate_avaliable_data`.
        let b = unsafe { std::slice::from_raw_parts(data, sz as usize) };
        let field = String::from_utf8_lossy(b);
        let mut name_value = field.splitn(2, '=');
        let name = name_value.next().unwrap();
        let value = name_value.next().unwrap();
        }
    }
}
*/

// A single log entry from journal.
pub type JournalRecord = BTreeMap<String, String>;

/// Represents the set of journal files to read.
#[deprecated(
    since = "0.8.0",
    note = "Use `OpenOptions` instead. `JournalFiles` doesn't completely represent the filtering/inclusion options"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum JournalFiles {
    /// The system-wide journal.
    System,
    /// The current user's journal.
    CurrentUser,
    /// All journal files, including other users'.
    All,
}

#[allow(deprecated)]
impl JournalFiles {
    fn as_flags(self) -> c_int {
        match self {
            JournalFiles::System => ffi::SD_JOURNAL_SYSTEM,
            JournalFiles::CurrentUser => ffi::SD_JOURNAL_CURRENT_USER,
            JournalFiles::All => 0,
        }
    }
}

/// A wrapper type that allows displaying a single entry in the journal
pub struct DisplayEntryData<'a> {
    // RULES:
    //  - we can't move the cursor/position in the journal (no seeking, no
    //   iteration/next/previous)
    //  - we have _total_ ownership over data iteration. Do what ever necessary to get all the data
    //    we want
    journal: RefCell<&'a mut JournalRef>,
}

impl<'a> fmt::Display for DisplayEntryData<'a> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(fmt, "{{")?;

        let mut j = self.journal.borrow_mut();
        j.restart_data();
        loop {
            match j.enumerate_data() {
                Ok(Some(v)) => {
                    writeln!(fmt, " \"{}\",", std::str::from_utf8(v.data()).unwrap())?;
                }
                Ok(None) => break,
                Err(e) => {
                    writeln!(fmt, "E: {e:?}")?;
                    break;
                }
            }
        }

        writeln!(fmt, "}}")
    }
}

impl<'a> From<&'a mut JournalRef> for DisplayEntryData<'a> {
    fn from(v: &'a mut JournalRef) -> Self {
        Self {
            journal: RefCell::new(v),
        }
    }
}

/// Seeking position in journal.
///
/// Note: variants corresponding to [`Journal::next_skip()`] and [`Journal::previous_skip()`] are
/// omitted because those are treated by sd-journal as pieces of journal iteration in that when
/// they complete the journal is at a specific entry. All the seek type operations don't behave as
/// part of iteration, and don't place the journal at a specific entry (iteration must be used to
/// move to a journal entry).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum JournalSeek {
    Head,
    Tail,
    ClockMonotonic { boot_id: Id128, usec: u64 },
    ClockRealtime { usec: u64 },
    Cursor { cursor: String },
}

#[derive(Clone, Debug)]
pub enum JournalWaitResult {
    Nop,
    Append,
    Invalidate,
}

/// Open a [`Journal`], using custom options.
///
/// This corresponds to [`sd_journal_open_namespace()`] and [`sd_journal_open()`].
///
/// `sd_journal_open()`: https://www.freedesktop.org/software/systemd/man/sd_journal_open.html
/// `sd_journal_open_namespace()`: https://www.freedesktop.org/software/systemd/man/sd_journal_open.html
///
/// # Examples
///
/// ```
/// use systemd::{Journal, journal};
/// let _ : Journal = journal::OpenOptions::default()
///     .current_user(true)
///     .open().unwrap();
/// ```
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    current_user: bool,
    system: bool,
    local_only: bool,
    runtime_only: bool,
    all_namespaces: bool,
    include_default_namespace: bool,
    extra_raw_flags: libc::c_int,
}

impl OpenOptions {
    /// Open the journal files of the current user.
    ///
    /// If neither this nor `system` is `true`, all files will be opened.
    ///
    /// This corresponds to `SD_JOURNAL_CURRENT_USER`
    pub fn current_user(&mut self, current_user: bool) -> &mut Self {
        self.current_user = current_user;
        self
    }

    /// Open the journal files of system services and the kernel
    ///
    /// If neither this nor `current_user` is `true`, all files will be opened
    ///
    /// This corresponds to `SD_JOURNAL_SYSTEM`
    pub fn system(&mut self, system: bool) -> &mut Self {
        self.system = system;
        self
    }

    /// Only journal files generated on the local machine will be opened
    ///
    /// This corresponds to `SD_JOURNAL_LOCAL_ONLY`
    pub fn local_only(&mut self, local_only: bool) -> &mut Self {
        self.local_only = local_only;
        self
    }

    /// Only volatile journal files will be opened, excluding those stored on persistent storage
    ///
    /// This corresponds to `SD_JOURNAL_RUNTIME_ONLY`
    pub fn runtime_only(&mut self, runtime_only: bool) -> &mut Self {
        self.runtime_only = runtime_only;
        self
    }

    /// Access all defined namespaces simultaneously (`namespace` is ignored if this is `true`)
    ///
    /// This corresponds to `SD_JOURNAL_ALL_NAMESPACES`
    pub fn all_namespaces(&mut self, all_namespaces: bool) -> &mut Self {
        self.all_namespaces = all_namespaces;
        self
    }

    /// The specified `namespace` and the default namespace are accessed but no others
    ///
    /// If `namespace` is not provided, this has no effect.
    ///
    /// This corresponds to `SD_JOURNAL_INCLUDE_DEFAULT_NAMESPACE`
    pub fn include_default_namespace(&mut self, include_default_namespace: bool) -> &mut Self {
        self.include_default_namespace = include_default_namespace;
        self
    }

    /// Supply any additional flags to the `open*()` function
    pub fn extra_raw_flags(&mut self, extra_raw_flags: libc::c_int) -> &mut Self {
        self.extra_raw_flags = extra_raw_flags;
        self
    }

    /// Open the log journal for reading. Entries included are dependent on options.
    ///
    /// This corresponds to [`sd_journal_open()`]
    ///
    /// `sd_journal_open()`: https://www.freedesktop.org/software/systemd/man/sd_journal_open.html
    pub fn open(&self) -> Result<Journal> {
        Journal::open_with_opts(self)
    }

    /// Open the log journal for reading in the given namespace. Entries included are dependent on
    /// options.
    ///
    /// Note that some options (`SD_JOURNAL_ALL_NAMESPACES`) affect whether `namespace` is
    /// considered. Our API doesn't check for unused data here, but users are encouraged to avoid
    /// passing unused data by using [`OpenOptions::open()`] instead when a namespace argument is
    /// not required.
    ///
    /// This corresponds to [`sd_journal_open_namespace()`]
    ///
    /// `sd_journal_open_namespace()`: https://www.freedesktop.org/software/systemd/man/sd_journal_open.html
    #[cfg(feature = "systemd_v245")]
    #[cfg_attr(feature = "unstable-doc-cfg", doc(cfg(feature = "systemd_v245")))]
    pub fn open_namespace<'a, A: CStrArgument<'a>>(&self, namespace: A) -> Result<Journal> {
        Journal::open_with_opts_ns(Some(namespace), self)
    }
}

/// Open a journal, specifying a directory
#[derive(Clone, Debug, Default)]
pub struct OpenDirectoryOptions {
    os_root: bool,
    current_user: bool,
    system: bool,
    extra_raw_flags: libc::c_int,
}

impl OpenDirectoryOptions {
    /// If true, journal files are searched for below the usual `/var/log/journal` and
    /// `/run/log/journal` relative to the specified directory instead of directly beneath it
    pub fn os_root(&mut self, os_root: bool) -> &mut Self {
        self.os_root = os_root;
        self
    }

    /// Open the journal files of the current user.
    ///
    /// If neither this nor `system` is `true`, all files will be opened.
    ///
    /// This corresponds to `SD_JOURNAL_CURRENT_USER`
    pub fn current_user(&mut self, current_user: bool) -> &mut Self {
        self.current_user = current_user;
        self
    }

    /// Open the journal files of system services and the kernel
    ///
    /// If neither this nor `current_user` is `true`, all files will be opened
    ///
    /// This corresponds to `SD_JOURNAL_SYSTEM`
    pub fn system(&mut self, system: bool) -> &mut Self {
        self.system = system;
        self
    }

    /// Supply any additional flags to the `open*()` function
    pub fn extra_raw_flags(&mut self, extra_raw_flags: libc::c_int) -> &mut Self {
        self.extra_raw_flags = extra_raw_flags;
        self
    }

    /// Open the journal corresponding to this directory path
    pub fn open_directory<'a, A: CStrArgument<'a>>(&self, directory: A) -> Result<Journal> {
        Journal::open_with_opts_dir(directory, self)
    }

    /*
    unsafe pub fn open_directory_fd<A: AsRawFd>(&self, directory: A) -> Result<Journal> {
        todo!()
    }
    */
}

/// Open a journal, specifying one or more files
///
/// Note that when used on a live journal, files may be rotated at any time and as a result the
/// opening of specific files is inherently racy.
#[derive(Clone, Debug, Default)]
pub struct OpenFilesOptions {
    extra_raw_flags: libc::c_int,
}

impl OpenFilesOptions {
    /// Supply any additional flags to the `open*()` function
    ///
    /// Note that as of writing, no flags are accepted by the underlying function in sd-journal
    pub fn extra_raw_flags(&mut self, extra_raw_flags: libc::c_int) -> &mut Self {
        self.extra_raw_flags = extra_raw_flags;
        self
    }

    /// Open a journal, giving one or more paths to files
    pub fn open_files<'a, A: CStrArgument<'a>, I: IntoIterator<Item = A>>(
        &self,
        files: I,
    ) -> Result<Journal> {
        Journal::open_with_opts_files(files, self)
    }

    /*
    /// Open a journal, giving one or more file descriptors referring to open files
    unsafe pub fn open_files_fd<A: AsRawFd, I: IntoIterator<Item = A>> (
        &self,
        files: I,
    ) -> Result<Journal> {
        todo!()
    }
    */
}

impl Journal {
    fn open_with_opts(opts: &OpenOptions) -> Result<Journal> {
        let mut flags = opts.extra_raw_flags;
        if opts.current_user {
            flags |= ffi::SD_JOURNAL_CURRENT_USER;
        }
        if opts.system {
            flags |= ffi::SD_JOURNAL_SYSTEM;
        }
        if opts.local_only {
            flags |= ffi::SD_JOURNAL_LOCAL_ONLY;
        }
        if opts.local_only {
            flags |= ffi::SD_JOURNAL_LOCAL_ONLY;
        }
        if opts.runtime_only {
            flags |= ffi::SD_JOURNAL_RUNTIME_ONLY;
        }
        if opts.all_namespaces {
            flags |= ffi::SD_JOURNAL_ALL_NAMESPACES;
        }
        if opts.include_default_namespace {
            flags |= ffi::SD_JOURNAL_INCLUDE_DEFAULT_NAMESPACE;
        }

        let mut jp = MaybeUninit::uninit();
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_open(jp.as_mut_ptr(), flags) },
            "sd_journal_open",
        )?;
        Ok(unsafe { Journal::from_ptr(jp.assume_init()) })
    }

    #[cfg(feature = "systemd_v245")]
    fn open_with_opts_ns<'a, A: CStrArgument<'a>>(
        namespace: Option<A>,
        opts: &OpenOptions,
    ) -> Result<Journal> {
        let mut flags = opts.extra_raw_flags;
        if opts.current_user {
            flags |= ffi::SD_JOURNAL_CURRENT_USER;
        }
        if opts.system {
            flags |= ffi::SD_JOURNAL_SYSTEM;
        }
        if opts.local_only {
            flags |= ffi::SD_JOURNAL_LOCAL_ONLY;
        }
        if opts.local_only {
            flags |= ffi::SD_JOURNAL_LOCAL_ONLY;
        }
        if opts.runtime_only {
            flags |= ffi::SD_JOURNAL_RUNTIME_ONLY;
        }
        if opts.all_namespaces {
            flags |= ffi::SD_JOURNAL_ALL_NAMESPACES;
        }
        if opts.include_default_namespace {
            flags |= ffi::SD_JOURNAL_INCLUDE_DEFAULT_NAMESPACE;
        }

        let ns = namespace
            .map(|a| {
                a.try_into_cstr()
                    .map_err(|error| error.with_argument("namespace"))
            })
            .transpose()?;
        let ns_p = ns
            .as_ref()
            .map(|a| a.as_ref().as_ptr())
            .unwrap_or(ptr::null());
        let mut jp = MaybeUninit::uninit();
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_open_namespace(jp.as_mut_ptr(), ns_p, flags) },
            "sd_journal_open_namespace",
        )?;
        Ok(unsafe { Journal::from_ptr(jp.assume_init()) })
    }

    fn open_with_opts_dir<'a, A: CStrArgument<'a>>(
        directory: A,
        opts: &OpenDirectoryOptions,
    ) -> Result<Journal> {
        let mut flags = opts.extra_raw_flags;
        if opts.os_root {
            flags |= ffi::SD_JOURNAL_OS_ROOT;
        }
        if opts.current_user {
            flags |= ffi::SD_JOURNAL_CURRENT_USER;
        }
        if opts.system {
            flags |= ffi::SD_JOURNAL_SYSTEM;
        }

        let d_path = directory
            .try_into_cstr()
            .map_err(|error| error.with_argument("directory"))?;
        let mut jp = MaybeUninit::uninit();
        crate::ffi_result_with_context(
            unsafe {
                ffi::sd_journal_open_directory(jp.as_mut_ptr(), d_path.as_ref().as_ptr(), flags)
            },
            "sd_journal_open_directory",
        )?;
        Ok(unsafe { Journal::from_ptr(jp.assume_init()) })
    }

    fn open_with_opts_files<'a, A: CStrArgument<'a>, I: IntoIterator<Item = A>>(
        files: I,
        opts: &OpenFilesOptions,
    ) -> Result<Journal> {
        let mut file_cstrs = Vec::new();
        for i in files {
            file_cstrs.push(
                i.try_into_cstr()
                    .map_err(|error| error.with_argument("files"))?,
            );
        }

        let mut file_ptrs = Vec::new();
        for i in &file_cstrs {
            file_ptrs.push(i.as_ref().as_ptr());
        }

        file_ptrs.push(ptr::null());

        let mut jp = MaybeUninit::uninit();
        crate::ffi_result_with_context(
            unsafe {
                ffi::sd_journal_open_files(
                    jp.as_mut_ptr(),
                    file_ptrs.as_ptr(),
                    opts.extra_raw_flags,
                )
            },
            "sd_journal_open_files",
        )?;

        Ok(unsafe { Journal::from_ptr(jp.assume_init()) })
    }

    /// Open a `Journal` corresponding to `files` for reading
    ///
    /// If the calling process doesn't have permission to read the system journal, a call to
    /// `Journal::open` with `System` or `All` will succeed, but system journal entries won't be
    /// included. This behavior is due to systemd.
    ///
    /// If `runtime_only` is true, include only journal entries from the current boot. If false,
    /// include all entries.
    ///
    /// If `local_only` is true, include only journal entries originating from localhost. If false,
    /// include all entries.
    #[deprecated(
        since = "0.8.0",
        note = "Use `OpenOptions` instead. It removes the blind boolean options, and allows complete specification of the selected/filtered files"
    )]
    #[allow(deprecated)]
    pub fn open(files: JournalFiles, runtime_only: bool, local_only: bool) -> Result<Journal> {
        OpenOptions::default()
            .extra_raw_flags(files.as_flags())
            .local_only(local_only)
            .runtime_only(runtime_only)
            .open()
    }
}

impl JournalRef {
    /// Returns a file descriptor  a file descriptor that may be
    /// asynchronously polled in an external event loop and is signaled as
    /// soon as the journal changes, because new entries or files were added,
    /// rotation took place, or files have been deleted, and similar. The
    /// file descriptor is suitable for usage in poll(2).
    ///
    /// This corresponds to [`sd_journal_get_fd`]
    ///
    /// [`sd_journal_get_fd`]: https://www.freedesktop.org/software/systemd/man/sd_journal_get_fd.html
    #[inline]
    pub fn fd(&self) -> Result<c_int> {
        ffi_result(
            unsafe { ffi::sd_journal_get_fd(self.as_ptr()) },
            "sd_journal_get_fd",
        )
    }

    /// Like [`Self::fd`], but borrows the file descriptor from the journal.
    #[inline]
    pub fn borrow_fd(&self) -> Result<BorrowedFd<'_>> {
        let fd = self.fd()?;
        // SAFETY: libsystemd keeps this descriptor open until sd_journal_close,
        // which only runs when the journal is dropped, so not while borrowed.
        // This is not documented, but holds in the source of v239 and v258.
        Ok(unsafe { BorrowedFd::borrow_raw(fd) })
    }

    /// Returns the total disk space used by journal files currently accessible
    /// through this `Journal` handle, in bytes.
    ///
    /// Corresponds to `sd_journal_get_usage()`.
    pub fn usage(&self) -> Result<u64> {
        let mut bytes: u64 = 0;
        ffi_result(
            unsafe { ffi::sd_journal_get_usage(self.as_ptr(), &mut bytes) },
            "sd_journal_get_usage",
        )?;
        Ok(bytes)
    }

    /// Returns `true` if persistent journal files have been found under `/var`.
    ///
    /// This reports journal file discovery, not the type of the underlying filesystem.
    ///
    /// Corresponds to `sd_journal_has_persistent_files()`.
    pub fn has_persistent_files(&self) -> Result<bool> {
        let r = ffi_result(
            unsafe { ffi::sd_journal_has_persistent_files(self.as_ptr()) },
            "sd_journal_has_persistent_files",
        )?;
        Ok(r > 0)
    }

    /// Returns `true` if runtime journal files have been found under `/run`.
    ///
    /// This reports journal file discovery, not the type of the underlying filesystem.
    ///
    /// Corresponds to `sd_journal_has_runtime_files()`.
    pub fn has_runtime_files(&self) -> Result<bool> {
        let r = ffi_result(
            unsafe { ffi::sd_journal_has_runtime_files(self.as_ptr()) },
            "sd_journal_has_runtime_files",
        )?;
        Ok(r > 0)
    }

    /// Fields that are longer that this number of bytes _may_ be truncated when retrieved by this [`Journal`]
    /// instance.
    ///
    /// Use [`set_data_threshold()`] to adjust.
    pub fn data_threshold(&mut self) -> Result<usize> {
        let mut curr_thresh = MaybeUninit::uninit();
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_get_data_threshold(self.as_ptr(), curr_thresh.as_mut_ptr()) },
            "sd_journal_get_data_threshold",
        )?;

        Ok(unsafe { curr_thresh.assume_init() })
    }

    /// Set the number of bytes after which returned fields _may_ be truncated when retrieved by
    /// this [`Journal`] instance.
    ///
    /// Setting this as small as possible for your application can allow the library to avoid
    /// decompressing large objects in full.
    pub fn set_data_threshold(&mut self, new_theshold: usize) -> Result<()> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_set_data_threshold(self.as_ptr(), new_theshold) },
            "sd_journal_set_data_threshold",
        )?;

        Ok(())
    }

    /// Get the data associated with a particular field from the current journal entry
    ///
    /// Note that this may be affected by the current data threshold, see `data_threshold()` and
    /// `set_data_threshold()`.
    ///
    /// Note: the use of `&mut` here is because calls to some (though not all) other journal
    /// functions can invalidate the reference returned within [`JournalEntryField`]. In particular:
    /// any other obtaining of data (enumerate, etc) or any adjustment of the read pointer
    /// (seeking, etc) invalidates the returned reference.
    ///
    /// Corresponds to `sd_journal_get_data()`.
    pub fn get_data<'a, A: CStrArgument<'a>>(
        &mut self,
        field: A,
    ) -> Result<Option<JournalEntryField<'_>>> {
        let mut data = MaybeUninit::uninit();
        let mut data_len = MaybeUninit::uninit();
        let f = field
            .try_into_cstr()
            .map_err(|error| error.with_argument("field"))?;
        match crate::ffi_result_with_context(
            unsafe {
                ffi::sd_journal_get_data(
                    self.as_ptr(),
                    f.as_ref().as_ptr(),
                    data.as_mut_ptr(),
                    data_len.as_mut_ptr(),
                )
            },
            "sd_journal_get_data",
        ) {
            Ok(_) => Ok(Some(
                unsafe { slice::from_raw_parts(data.assume_init(), data_len.assume_init()) }.into(),
            )),
            Err(ref e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Restart the iteration done by [`enumerate_data()`] and [`enumerate_avaliable_data()`] over
    /// fields of the current entry.
    ///
    /// Corresponds to `sd_journal_restart_data()`
    pub fn restart_data(&mut self) {
        unsafe { ffi::sd_journal_restart_data(self.as_ptr()) }
    }

    /// Obtain the next data
    ///
    /// Corresponds to `sd_journal_enumerate_data()`
    pub fn enumerate_data(&mut self) -> Result<Option<JournalEntryField<'_>>> {
        let mut data = MaybeUninit::uninit();
        let mut data_len = MaybeUninit::uninit();
        let r = crate::ffi_result_with_context(
            unsafe {
                ffi::sd_journal_enumerate_data(
                    self.as_ptr(),
                    data.as_mut_ptr(),
                    data_len.as_mut_ptr(),
                )
            },
            "sd_journal_enumerate_data",
        );

        let v = r?;

        if v == 0 {
            return Ok(None);
        }

        // WARNING: slice is only valid until next call to one of `sd_journal_enumerate_data`,
        // `sd_journal_get_data`, or `sd_journal_enumerate_avaliable_data`. This invariant is
        // maintained by our use of `&mut` above.
        let b = unsafe { std::slice::from_raw_parts(data.assume_init(), data_len.assume_init()) };
        Ok(Some(b.into()))
    }

    /// Obtain a display-able that display's the current entrie's fields
    pub fn display_entry_data(&mut self) -> DisplayEntryData<'_> {
        self.into()
    }

    /// Collect all fields of the current journal entry into a map
    ///
    /// A convenience wrapper around [`enumerate_data()`] and [`restart_data()`].
    ///
    /// This allocates/copies a lot of data. Consider using [`enumerate_data()`], etc, directly if
    /// your use case doesn't require obtaining a copy of all fields.
    fn collect_entry(&mut self) -> Result<JournalRecord> {
        let mut ret: JournalRecord = BTreeMap::new();

        self.restart_data();

        while let Some(d) = self.enumerate_data()? {
            ret.insert(
                String::from_utf8_lossy(d.name()).into(),
                String::from_utf8_lossy(d.value().unwrap()).into(),
            );
        }

        Ok(ret)
    }

    /// Prepare enumeration of unique values for a specified field across all accessible entries.
    ///
    /// Journal match filters set with [`Self::match_add()`] do not restrict this enumeration.
    ///
    /// After calling this, use [`enumerate_unique()`] to iterate through the unique values and
    /// [`restart_unique()`] to reset the enumeration.
    ///
    /// Corresponds to `sd_journal_query_unique()`.
    pub fn query_unique<'a, A: CStrArgument<'a>>(&mut self, field: A) -> Result<()> {
        let f = field
            .try_into_cstr()
            .map_err(|error| error.with_argument("field"))?;
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_query_unique(self.as_ptr(), f.as_ref().as_ptr()) },
            "sd_journal_query_unique",
        )
        .map(|_| ())
    }

    /// Restart the iteration of unique values previously set up by [`query_unique()`].
    ///
    /// Corresponds to `sd_journal_restart_unique()`.
    pub fn restart_unique(&mut self) {
        unsafe { ffi::sd_journal_restart_unique(self.as_ptr()) }
    }

    /// Obtain the next unique value for the field selected with [`query_unique()`].
    ///
    /// The returned [`JournalEntryField`] wraps the raw "FIELD=value" bytes. Use
    /// [`JournalEntryField::value()`] to access only the value portion.
    ///
    /// Safety/lifetime notes are identical to those of [`enumerate_data()`]: the returned slice is
    /// only valid until the next call to one of the enumeration/get functions on this `JournalRef`.
    ///
    /// Corresponds to `sd_journal_enumerate_unique()`.
    pub fn enumerate_unique(&mut self) -> Result<Option<JournalEntryField<'_>>> {
        let mut data = MaybeUninit::<*const c_void>::uninit();
        let mut data_len = MaybeUninit::uninit();
        let r = crate::ffi_result_with_context(
            unsafe {
                ffi::sd_journal_enumerate_unique(
                    self.as_ptr(),
                    data.as_mut_ptr(),
                    data_len.as_mut_ptr(),
                )
            },
            "sd_journal_enumerate_unique",
        );

        let v = r?;

        if v == 0 {
            return Ok(None);
        }

        // SAFETY: see notes above; cast void pointer to u8 for slice construction.
        let ptr = unsafe { data.assume_init() } as *const u8;
        let b = unsafe { std::slice::from_raw_parts(ptr, data_len.assume_init()) };
        Ok(Some(b.into()))
    }

    /// Iterate over journal entries.
    ///
    /// Corresponds to `sd_journal_next()`
    // TODO: consider renaming
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<u64> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_next(self.as_ptr()) },
            "sd_journal_next",
        )
        .map(|v| v.try_into().unwrap())
    }

    /// Iterate over journal entries, skipping `skip_count` of them
    ///
    /// Corresponds to `sd_journal_next_skip()`
    pub fn next_skip(&mut self, skip_count: u64) -> Result<u64> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_next_skip(self.as_ptr(), skip_count) },
            "sd_journal_next_skip",
        )
        .map(|v| v.try_into().unwrap())
    }

    /// Iterate in reverse over journal entries
    ///
    /// Corresponds to `sd_journal_previous()`
    pub fn previous(&mut self) -> Result<u64> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_previous(self.as_ptr()) },
            "sd_journal_previous",
        )
        .map(|v| v.try_into().unwrap())
    }

    /// Iterate in reverse over journal entries, skipping `skip_count` of them.
    ///
    /// Corresponds to `sd_journal_previous_skip()`
    pub fn previous_skip(&mut self, skip_count: u64) -> Result<usize> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_previous_skip(self.as_ptr(), skip_count) },
            "sd_journal_previous_skip",
        )
        .map(|v| v.try_into().unwrap())
    }

    /// Read the next entry from the journal. Returns `Ok(None)` if there
    /// are no more entries to read.
    pub fn next_entry(&mut self) -> Result<Option<JournalRecord>> {
        if self.next()? == 0 {
            return Ok(None);
        }

        self.collect_entry().map(Some)
    }

    /// Read the previous entry from the journal. Returns `Ok(None)` if there
    /// are no more entries to read.
    pub fn previous_entry(&mut self) -> Result<Option<JournalRecord>> {
        if self.previous()? == 0 {
            return Ok(None);
        }

        self.collect_entry().map(Some)
    }

    /// Wait for next entry to arrive.
    /// Using a `wait_time` of `None` will wait for an unlimited period for new entries.
    /// Finite timeouts are truncated to microseconds. Values at or above
    /// `u64::MAX` microseconds return `EOVERFLOW`; that value denotes infinity.
    ///
    /// Corresponds to `sd_journal_wait()`.
    pub fn wait(&mut self, wait_time: Option<time::Duration>) -> Result<JournalWaitResult> {
        let time = wait_time
            .map(usec_from_duration)
            .transpose()?
            .unwrap_or(u64::MAX);

        match ffi_result(
            unsafe { ffi::sd_journal_wait(self.as_ptr(), time) },
            "sd_journal_wait",
        )? {
            ffi::SD_JOURNAL_NOP => Ok(JournalWaitResult::Nop),
            ffi::SD_JOURNAL_APPEND => Ok(JournalWaitResult::Append),
            ffi::SD_JOURNAL_INVALIDATE => Ok(JournalWaitResult::Invalidate),
            _ => Err(Error::new(InvalidData, "Failed to wait for changes")),
        }
    }

    /// Get the journal state after receiving an an event when polling the journal file descriptor.
    pub fn process(&mut self) -> Result<JournalWaitResult> {
        match ffi_result(
            unsafe { ffi::sd_journal_process(self.as_ptr()) },
            "sd_journal_process",
        )? {
            ffi::SD_JOURNAL_NOP => Ok(JournalWaitResult::Nop),
            ffi::SD_JOURNAL_APPEND => Ok(JournalWaitResult::Append),
            ffi::SD_JOURNAL_INVALIDATE => Ok(JournalWaitResult::Invalidate),
            _ => Err(Error::new(InvalidData, "Failed to process journal")),
        }
    }

    /// Read the next entry, waiting if no entry is currently available.
    /// Existing entries after the cursor are returned immediately. To follow
    /// only new entries, seek to the journal's tail before calling this method.
    ///
    /// Returns `Ok(None)` only after the given wait time expires without an
    /// entry. `None` waits indefinitely, including across file-change events
    /// that do not produce a matching entry.
    pub fn await_next_entry(
        &mut self,
        wait_time: Option<time::Duration>,
    ) -> Result<Option<JournalRecord>> {
        let started = time::Instant::now();
        loop {
            if let Some(entry) = self.next_entry()? {
                return Ok(Some(entry));
            }
            let remaining = match wait_time {
                Some(timeout) => {
                    let elapsed = started.elapsed();
                    if elapsed >= timeout {
                        return Ok(None);
                    }
                    Some(timeout - elapsed)
                }
                None => None,
            };
            // A notification can reflect rotation or an internal refresh rather
            // than a matching entry. Retry with the caller's remaining budget.
            self.wait(remaining)?;
        }
    }

    /// Iterate through all elements from the current cursor, then await the
    /// next entry(s) and wait again.
    pub fn watch_all_elements<F>(&mut self, mut f: F) -> Result<()>
    where
        F: FnMut(JournalRecord) -> Result<()>,
    {
        loop {
            let candidate = self.next_entry()?;
            let rec = match candidate {
                Some(rec) => rec,
                None => loop {
                    if let Some(r) = self.await_next_entry(None)? {
                        break r;
                    }
                },
            };
            f(rec)?
        }
    }

    /// Corresponds to `sd_journal_seek_head()`
    pub fn seek_head(&mut self) -> Result<()> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_seek_head(self.as_ptr()) },
            "sd_journal_seek_head",
        )?;

        Ok(())
    }

    /// Corresponds to `sd_journal_seek_tail()`
    pub fn seek_tail(&mut self) -> Result<()> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_seek_tail(self.as_ptr()) },
            "sd_journal_seek_tail",
        )?;

        Ok(())
    }

    /// Corresponds to `sd_journal_seek_monotonic_usec()`
    pub fn seek_monotonic_usec(&mut self, boot_id: Id128, usec: u64) -> Result<()> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_seek_monotonic_usec(self.as_ptr(), *boot_id.as_raw(), usec) },
            "sd_journal_seek_monotonic_usec",
        )?;

        Ok(())
    }

    /// Corresponds to `sd_journal_seek_realtime_usec()`
    pub fn seek_realtime_usec(&mut self, usec: u64) -> Result<()> {
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_seek_realtime_usec(self.as_ptr(), usec) },
            "sd_journal_seek_realtime_usec",
        )?;

        Ok(())
    }

    /// Corresponds to `sd_journal_seek_cursor()`
    pub fn seek_cursor<'a, A: CStrArgument<'a>>(&mut self, cursor: A) -> Result<()> {
        let c = cursor
            .try_into_cstr()
            .map_err(|error| error.with_argument("cursor"))?;
        crate::ffi_result_with_context(
            unsafe { ffi::sd_journal_seek_cursor(self.as_ptr(), c.as_ref().as_ptr()) },
            "sd_journal_seek_cursor",
        )?;

        Ok(())
    }

    /// Seek to a specific position in journal using a general `JournalSeek`
    ///
    /// Note: after seeking, this [`Journal`] does not refer to any entry (and consequently can not
    /// obtain information about an entry, like [`cursor()`], etc). Use the iteration functions
    /// ([`next()`], [`previous()`], [`next_skip()`], and [`previous_skip()`]) to move onto an
    /// entry.
    pub fn seek(&mut self, seek: JournalSeek) -> Result<()> {
        match seek {
            JournalSeek::Head => self.seek_head()?,
            JournalSeek::Tail => {
                self.seek_tail()?;
            }
            JournalSeek::ClockMonotonic { boot_id, usec } => {
                self.seek_monotonic_usec(boot_id, usec)?;
            }
            JournalSeek::ClockRealtime { usec } => {
                self.seek_realtime_usec(usec)?;
            }
            JournalSeek::Cursor { cursor } => {
                self.seek_cursor(cursor)?;
            }
        };

        Ok(())
    }

    /// Returns the cursor of current journal entry.
    pub fn cursor(&self) -> Result<String> {
        let mut c_cursor: *const c_char = ptr::null_mut();

        ffi_result(
            unsafe { ffi::sd_journal_get_cursor(self.as_ptr(), &mut c_cursor) },
            "sd_journal_get_cursor",
        )?;
        let cursor = unsafe { free_cstring(c_cursor as *mut _).unwrap() };
        Ok(cursor)
    }

    /// Test if a given cursor matches the current postition in the journal
    ///
    /// Corresponds to `sd_journal_test_cursor()`.
    pub fn test_cursor<'a, A: CStrArgument<'a>>(&self, cursor: A) -> Result<bool> {
        let c = cursor
            .try_into_cstr()
            .map_err(|error| error.with_argument("cursor"))?;
        ffi_result(
            unsafe { ffi::sd_journal_test_cursor(self.as_ptr(), c.as_ref().as_ptr()) },
            "sd_journal_test_cursor",
        )
        .map(|v| v != 0)
    }

    /// Returns timestamp at which current journal entry was recorded.
    pub fn timestamp(&self) -> Result<time::SystemTime> {
        Ok(system_time_from_realtime_usec(self.timestamp_usec()?))
    }

    /// Returns timestamp at which current journal entry was recorded in u64 format.
    pub fn timestamp_usec(&self) -> Result<u64> {
        let mut timestamp_us: u64 = 0;
        ffi_result(
            unsafe { ffi::sd_journal_get_realtime_usec(self.as_ptr(), &mut timestamp_us) },
            "sd_journal_get_realtime_usec",
        )?;
        Ok(timestamp_us)
    }

    /// Returns monotonic timestamp and boot ID at which current journal entry was recorded.
    pub fn monotonic_timestamp(&self) -> Result<(u64, Id128)> {
        let mut monotonic_timestamp_us: u64 = 0;
        let mut id = Id128::default();
        ffi_result(
            unsafe {
                ffi::sd_journal_get_monotonic_usec(
                    self.as_ptr(),
                    &mut monotonic_timestamp_us,
                    &mut id.inner,
                )
            },
            "sd_journal_get_monotonic_usec",
        )?;
        Ok((monotonic_timestamp_us, id))
    }

    /// Returns monotonic timestamp at which current journal entry was recorded. Returns an error if
    /// the current entry is not from the current system boot.
    pub fn monotonic_timestamp_current_boot(&self) -> Result<u64> {
        let mut monotonic_timestamp_us: u64 = 0;
        ffi_result(
            unsafe {
                ffi::sd_journal_get_monotonic_usec(
                    self.as_ptr(),
                    &mut monotonic_timestamp_us,
                    ptr::null_mut(),
                )
            },
            "sd_journal_get_monotonic_usec",
        )?;
        Ok(monotonic_timestamp_us)
    }

    /// Returns the realtime cutoff timestamps of the journal.
    /// (i.e. the timestamps of the first and last entries)
    ///
    /// Timestamps are in microseconds since the Unix epoch. Returns `None` if the journal
    /// contains no suitable entries.
    ///
    /// Corresponds to `sd_journal_get_cutoff_realtime_usec()`.
    pub fn cutoff_realtime_usec(&self) -> Result<Option<(u64, u64)>> {
        let mut from: u64 = 0;
        let mut to: u64 = 0;
        let r = ffi_result(
            unsafe { ffi::sd_journal_get_cutoff_realtime_usec(self.as_ptr(), &mut from, &mut to) },
            "sd_journal_get_cutoff_realtime_usec",
        )?;
        Ok(if r == 0 { None } else { Some((from, to)) })
    }

    /// Returns the realtime cutoff timestamps of the journal as SystemTime.
    ///
    /// Returns `None` if the journal contains no suitable entries.
    pub fn cutoff_realtime(&self) -> Result<Option<(time::SystemTime, time::SystemTime)>> {
        Ok(self.cutoff_realtime_usec()?.map(|(from, to)| {
            (
                system_time_from_realtime_usec(from),
                system_time_from_realtime_usec(to),
            )
        }))
    }

    /// Returns the monotonic cutoff timestamps of the journal for the given boot ID.
    ///
    /// Timestamps are in microseconds since boot. Returns `None` if the journal contains
    /// no suitable entries for this boot ID.
    ///
    /// Corresponds to `sd_journal_get_cutoff_monotonic_usec()`.
    pub fn cutoff_monotonic_usec(&self, boot_id: Id128) -> Result<Option<(u64, u64)>> {
        let mut from: u64 = 0;
        let mut to: u64 = 0;
        let r = ffi_result(
            unsafe {
                ffi::sd_journal_get_cutoff_monotonic_usec(
                    self.as_ptr(),
                    boot_id.inner,
                    &mut from,
                    &mut to,
                )
            },
            "sd_journal_get_cutoff_monotonic_usec",
        )?;
        Ok(if r == 0 { None } else { Some((from, to)) })
    }

    /// Returns the monotonic cutoff timestamps of the journal for the current boot.
    ///
    /// Returns `None` if the journal contains no suitable entries for the current boot.
    pub fn cutoff_monotonic_usec_current_boot(&self) -> Result<Option<(u64, u64)>> {
        let boot_id = Id128::from_boot()?;
        self.cutoff_monotonic_usec(boot_id)
    }

    /// Adds a match by which to filter the entries of the journal.
    /// If a match is applied, only entries with this field set will be iterated.
    pub fn match_add<T: Into<Vec<u8>>>(&mut self, key: &str, val: T) -> Result<&mut JournalRef> {
        let mut filter = Vec::<u8>::from(key);
        filter.push(b'=');
        filter.extend(val.into());
        let data = filter.as_ptr() as *const c_void;
        let datalen = filter.len() as size_t;
        ffi_result(
            unsafe { ffi::sd_journal_add_match(self.as_ptr(), data, datalen) },
            "sd_journal_add_match",
        )?;
        Ok(self)
    }

    /// Inserts a disjunction (i.e. logical OR) in the match list.
    pub fn match_or(&mut self) -> Result<&mut JournalRef> {
        ffi_result(
            unsafe { ffi::sd_journal_add_disjunction(self.as_ptr()) },
            "sd_journal_add_disjunction",
        )?;
        Ok(self)
    }

    /// Inserts a conjunction (i.e. logical AND) in the match list.
    pub fn match_and(&mut self) -> Result<&mut JournalRef> {
        ffi_result(
            unsafe { ffi::sd_journal_add_conjunction(self.as_ptr()) },
            "sd_journal_add_conjunction",
        )?;
        Ok(self)
    }

    /// Flushes all matches, disjunction and conjunction terms.
    /// After this call all filtering is removed and all entries in
    /// the journal will be iterated again.
    pub fn match_flush(&mut self) -> Result<&mut JournalRef> {
        unsafe { ffi::sd_journal_flush_matches(self.as_ptr()) };
        Ok(self)
    }
}

impl AsRawFd for JournalRef {
    #[inline]
    fn as_raw_fd(&self) -> c_int {
        self.fd().unwrap()
    }
}

impl AsFd for JournalRef {
    #[inline]
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.borrow_fd().unwrap()
    }
}

#[cfg(test)]
mod formatting_tests {
    use super::*;

    #[test]
    fn default_message_and_metadata_are_preserved() {
        for (level, priority) in [
            (Level::Error, "PRIORITY=3"),
            (Level::Warn, "PRIORITY=4"),
            (Level::Info, "PRIORITY=5"),
            (Level::Debug, "PRIORITY=6"),
            (Level::Trace, "PRIORITY=7"),
        ] {
            let record = Record::builder()
                .args(format_args!("  unchanged\nmessage\0  "))
                .level(level)
                .target("my-service")
                .file(Some("service.rs"))
                .line(Some(42))
                .module_path(Some("service::worker"))
                .build();
            let fields = format_record(&record, &default_formatter).unwrap();
            assert_eq!(
                fields.map(|field| field.unwrap()),
                [
                    priority,
                    "MESSAGE=  unchanged\nmessage\0  ",
                    "TARGET=my-service",
                    "CODE_LINE=42",
                    "CODE_FILE=service.rs",
                    "CODE_FUNC=service::worker",
                ]
            );
        }
    }

    #[test]
    fn custom_message_keeps_structured_fields_and_borrows_state() {
        let prefix = String::from("worker");
        let logger = JournalLog::with_formatter(|out, record| {
            write!(out, "{prefix}: [{}] {}\n\0", record.target(), record.args())
        });
        let record = Record::builder()
            .args(format_args!("ready"))
            .level(Level::Warn)
            .target("my-service")
            .file(Some("service.rs"))
            .line(Some(42))
            .module_path(Some("service::worker"))
            .build();
        let fields = format_record(&record, &logger.formatter).unwrap();
        assert_eq!(
            fields.map(|field| field.unwrap()),
            [
                "PRIORITY=4",
                "MESSAGE=worker: [my-service] ready\n\0",
                "TARGET=my-service",
                "CODE_LINE=42",
                "CODE_FILE=service.rs",
                "CODE_FUNC=service::worker",
            ]
        );
    }

    #[test]
    fn empty_custom_message_and_missing_locations_are_supported() {
        let record = Record::builder().args(format_args!("ignored")).build();
        let fields = format_record(&record, &|_, _| Ok(())).unwrap();
        assert_eq!(
            fields.each_ref().map(|field| field.as_deref()),
            [
                Some("PRIORITY=5"),
                Some("MESSAGE="),
                Some("TARGET="),
                None,
                None,
                None,
            ]
        );
    }

    #[test]
    fn formatting_failure_returns_error_and_facade_ignores_it() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let logger = JournalLog::with_formatter(|out, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            out.write_str("partial message")?;
            Err(fmt::Error)
        });
        let record = Record::builder().build();
        let error = logger.log_record(&record).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.operation(), Some("format journal message"));
        assert_eq!(error.argument(), Some("formatter"));
        assert!(error
            .get_ref()
            .unwrap()
            .downcast_ref::<fmt::Error>()
            .is_some());
        Log::log(&logger, &record);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }
}
