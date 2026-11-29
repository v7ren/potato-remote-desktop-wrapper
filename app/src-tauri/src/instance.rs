//! One Solinear per computer. A second copy (the Start menu shortcut while start-at-login already runs one)
//! would start a second network helper on the same identity, and the two fight over every connection: streams
//! freeze a few seconds in. So a second launch only asks the running copy to show its window, then quits.
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const ADDR: &str = "127.0.0.1:57978"; // below Apollo's ports (57984 and up) and the agent's 57980
const HELLO: &[u8] = b"solinear show\n";

fn addr() -> SocketAddr {
    ADDR.parse().expect("valid address")
}

/// True if another copy answered (and will show its window): this one should quit.
pub fn ask_running_to_show() -> bool {
    let Ok(mut s) = TcpStream::connect_timeout(&addr(), Duration::from_millis(500)) else { return false };
    s.write_all(HELLO).is_ok()
}

/// Claim being the one copy. None: another got there first (it was asked to show itself).
pub fn claim() -> Option<TcpListener> {
    match TcpListener::bind(addr()) {
        Ok(l) => Some(l),
        Err(_) => {
            ask_running_to_show();
            None
        }
    }
}

/// Calls `show` for each later launch.
pub fn serve(l: TcpListener, show: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 32];
            let n = s.read(&mut buf).unwrap_or(0);
            if buf[..n] == *HELLO {
                show();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn second_launch_reaches_the_first() {
        let Ok(l) = TcpListener::bind(addr()) else { return }; // a real Solinear is running here: leave it be
        assert!(claim().is_none()); // the port is taken: a second copy quits
        let (tx, rx) = mpsc::channel();
        serve(l, move || tx.send(()).unwrap());
        assert!(ask_running_to_show());
        assert!(rx.recv_timeout(Duration::from_secs(3)).is_ok());
    }
}
