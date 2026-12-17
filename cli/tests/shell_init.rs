#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The shell scripts the `seam` binary prints name the `seam` command.

use std::process::Command;

fn printed(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_seam"))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn completions_and_the_picker_call_seam() {
    for shell in ["bash", "zsh"] {
        let init = printed(&["init", shell]);
        assert!(init.contains("seam query --cwd"), "{shell}");
        assert!(!init.contains("txcript"), "{shell}");
        assert!(
            !printed(&["completion", shell]).contains("txcript"),
            "{shell}"
        );
    }
}
