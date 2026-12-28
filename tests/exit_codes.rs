// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

//! The code the binary exits with when it panics. The engine runs on a
//! thread of its own, so a panic there ends the process only through what
//! `main` makes of the join, and a script reading the code would otherwise
//! take a run that fell over for one that finished.

/// `/dev/full` refuses every write, which `print!` panics on.
#[cfg(target_os = "linux")]
#[test]
fn a_panic_exits_with_what_one_on_the_main_thread_does() {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("linux has a /dev/full");
    let ran = std::process::Command::new(env!("CARGO_BIN_EXE_arche"))
        .arg("--help")
        .stdout(full)
        .output()
        .expect("the binary cargo built should start");
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(said.contains("panicked"), "{said}");
    assert_eq!(ran.status.code(), Some(101), "{said}");
}
