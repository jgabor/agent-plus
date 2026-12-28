//! A static `/init` for T1: it says nothing and waits forever, so only the
//! host can end its guest.

use std::thread;

fn main() {
    loop {
        thread::park();
    }
}
