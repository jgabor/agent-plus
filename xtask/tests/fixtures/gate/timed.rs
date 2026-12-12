#[cfg(target_os = "linux")]
#[test]
fn a() {
    let mut pid = std::process::id().to_string();
    while std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap() != "xtask\n" {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, after) = stat.rsplit_once(") ").unwrap();
        pid = after.split(' ').nth(1).unwrap().to_string();
    }
    let stat = format!("/proc/{pid}/stat");
    let signal = move |name: &str| {
        let sent = std::process::Command::new("kill")
            .args([name, &pid])
            .status();
        assert!(sent.unwrap().success());
    };
    signal("-STOP");
    while !std::fs::read_to_string(&stat).unwrap().contains(") T ") {
        std::thread::yield_now();
    }
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        signal("-CONT");
    });
}

#[test]
fn b() {
    std::thread::sleep(std::time::Duration::from_secs(4));
}

#[test]
fn c() {
    std::thread::sleep(std::time::Duration::from_secs(7));
}
