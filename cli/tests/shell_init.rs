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
        let completion = printed(&["completion", shell]);
        let registers = match shell {
            "bash" => "complete -F _seam -o bashdefault -o default seam",
            _ => "compdef _seam seam",
        };
        assert!(completion.contains(registers), "{shell}");
        assert!(!completion.contains("txcript"), "{shell}");
    }
}

/// Commands a reader would type: `txcript <subcommand>` names the old binary.
/// The crate and npm package keep the name; the changelog keeps its history.
#[test]
fn docs_and_sources_run_seam() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut stale = Vec::new();
    let mut dirs = vec![
        root.join("docs"),
        root.join("src"),
        root.join("cli/src"),
        root.join(".claude"),
    ];
    let mut files = vec![
        root.join("README.md"),
        root.join("AGENTS.md"),
        root.join("CONTRIBUTING.md"),
    ];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            let words: Vec<&str> = line
                .split(|c: char| c.is_whitespace() || c == '`')
                .collect();
            if words.windows(2).any(|w| {
                w[0].ends_with("txcript")
                    && !w[0].ends_with("/txcript")
                    && [
                        "list",
                        "continue",
                        "query",
                        "export",
                        "mcp",
                        "init",
                        "completion",
                        "view",
                        "crop",
                    ]
                    .contains(&w[1])
            }) {
                stale.push(format!("{}:{}", file.display(), n + 1));
            }
        }
    }
    assert_eq!(stale, Vec::<String>::new());
}
