pub mod amp;
pub mod antigravity;
pub mod campfire;
pub mod chatgpt;
pub mod claude_chat;
pub mod claude_code;
pub mod codex;
mod codex_exec;
pub mod cowork;
mod cowork_files;
pub mod cowork_remote;
pub mod cursor;
pub mod cursor_desktop;
pub mod fx;
pub mod grok;
pub mod grok_bot;
pub mod hermes;
pub mod opencode;
pub mod pi;
pub mod simple;

pub(crate) mod jsonl;

pub(crate) fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-' | '@' | ':' | '+' | ',')
        })
    {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

pub(crate) fn shell_path(path: &str) -> String {
    if path.starts_with('-') {
        shell_quote(&format!("./{path}"))
    } else {
        shell_quote(path)
    }
}

/// # Errors
/// The bare name's error, when `run` fails on it (and on the shim).
pub fn with_cmd_shim<T>(
    bin: &str,
    mut run: impl FnMut(&str) -> std::io::Result<T>,
) -> std::io::Result<T> {
    match run(bin) {
        Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::NotFound => {
            run(&format!("{bin}.cmd")).map_err(|_| e)
        }
        other => other,
    }
}

pub(crate) fn filter_map_parallel<T, U>(items: &[T], f: impl Fn(&T) -> Option<U> + Sync) -> Vec<U>
where
    T: Sync,
    U: Send,
{
    #[cfg(target_arch = "wasm32")]
    {
        items.iter().filter_map(f).collect()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let workers = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(items.len());
        if workers <= 1 || items.len() < 8 {
            return items.iter().filter_map(f).collect();
        }
        let chunk = items.len().div_ceil(workers);
        let f = &f;
        std::thread::scope(|scope| {
            let handles: Vec<_> = items
                .chunks(chunk)
                .map(|part| scope.spawn(move || part.iter().filter_map(f).collect::<Vec<U>>()))
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap_or_default())
                .collect()
        })
    }
}

pub(crate) fn checked_id_component(harness: &'static str, id: &str) -> crate::Result<()> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains(['/', '\\', ':'])
        && !id.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(crate::Error::Malformed {
            harness,
            detail: format!(
                "session id `{}` is not usable as a file name",
                id.escape_debug()
            ),
        })
    }
}

pub(crate) fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_missing_bare_name_tries_the_npm_shim_only_on_windows() {
        let mut tried = Vec::new();
        let result = super::with_cmd_shim("codex", |program| {
            tried.push(program.to_string());
            if program == "codex" {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            } else {
                Ok(())
            }
        });
        if cfg!(windows) {
            assert!(result.is_ok());
            assert_eq!(tried, ["codex", "codex.cmd"]);
        } else {
            assert!(result.is_err());
            assert_eq!(tried, ["codex"]);
        }
    }
}
