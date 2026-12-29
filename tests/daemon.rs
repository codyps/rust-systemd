extern crate systemd;

use std::net::{TcpListener, TcpStream};
use systemd::daemon;

#[test]
fn test_listen_fds() {
    assert!(daemon::listen_fds().ok().unwrap().is_empty());
}

#[test]
fn test_booted() {
    let result = daemon::booted();
    assert!(result.is_ok());
}

#[test]
fn test_watchdog_enabled() {
    let result = daemon::watchdog_enabled();
    assert!(result.is_ok());
    assert_eq!(result.ok().unwrap(), 0);
}

#[test]
fn test_notify() {
    let result = daemon::notify(
        [
            (daemon::STATE_READY, "1"),
            (daemon::STATE_STATUS, "Running test_notify()"),
        ]
        .iter(),
    );
    assert!(result.is_ok());
    assert!(!result.ok().unwrap()); // should fail, since this is not systemd-launched.
}

#[test]
fn tcp_listener_takes_over_a_listening_socket() {
    let original = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = original.local_addr().unwrap();
    let listener = daemon::tcp_listener(original.into()).unwrap();
    assert_eq!(listener.local_addr().unwrap(), address);
    TcpStream::connect(address).unwrap();
}

#[test]
fn tcp_listener_rejects_other_descriptors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let error = daemon::tcp_listener(stream.into()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}
