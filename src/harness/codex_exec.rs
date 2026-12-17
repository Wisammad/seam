//! Codex "code mode": the `exec` tool.
//!
//! Codex 0.17x exposes one model-facing tool, a `custom_tool_call` named
//! `exec` whose input is JavaScript. Every real tool is reached through it:
//! `text(await tools.exec_command({cmd:"git status"}))`. The output is a list
//! of content items: a status header (`Script completed\nWall time 0.1
//! seconds\nOutput:\n`), then one item per `text()` call. `exec_command`
//! answers with a JSON chunk `{chunk_id, wall_time_seconds, exit_code,
//! original_token_count, output}` (`session_id` in place of `exit_code` while
//! the command still runs); `apply_patch` answers `{}`. A script that prints
//! only a chunk's `.output`, or a command still running, stays whole: the
//! exit status is not in the output, or the session id has no slot.
//!
//! [`split`] reads a script back into the tool calls it made, each with its
//! own result, when that can be done exactly: a plain sequence of
//! `text(await tools.X(literal))` statements, or one
//! `text(await Promise.allSettled([...]))` over literal `exec_command` calls,
//! whose printed array is in call order. Anything else (variables, loops
//! over computed commands, template strings with `${}`) is left as the
//! `exec` call it is.
//!
//! The writer side ([`script`], [`header`], [`chunk`]) renders calls the way
//! Codex itself writes them.

use serde_json::{Map, Number, Value, json};
use std::fmt::Write as _;

/// One nested tool call recovered from a script, with its outcome.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Decoded {
    /// The nested tool, as named on `tools` (`exec_command`, `apply_patch`).
    pub name: String,
    /// Its argument: an object, or a string (`apply_patch`).
    pub args: Value,
    pub outcome: Outcome,
}

/// What one nested call returned.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    /// A command that finished with this exit code.
    Exited { code: i64, output: String },
    /// Any other tool's text result.
    Text(String),
    /// The script raised: the error text.
    Failed(String),
}

/// The status header Codex puts first in every `exec` output.
const COMPLETED: &str = "Script completed\nWall time ";
const FAILED: &str = "Script failed\nWall time ";

/// Recover the tool calls an `exec` script made, each with its own result.
/// `None` when the script is not one of the shapes that maps exactly.
pub(crate) fn split(script: &str, items: &[Value]) -> Option<Vec<Decoded>> {
    let (first, rest) = items.split_first()?;
    let texts: Vec<&str> = rest.iter().map(item_text).collect::<Option<_>>()?;
    let header = item_text(first)?;
    if header.starts_with(FAILED) {
        // A raised script names no call: only a script that is one call
        // statement and nothing else raised from that call.
        let [call] = <[Call; 1]>::try_from(sequence(script)?).ok()?;
        return Some(vec![Decoded {
            name: call.name,
            args: call.args,
            outcome: Outcome::Failed(texts.join("\n")),
        }]);
    }
    if !header.starts_with(COMPLETED) {
        return None;
    }
    sequence(script)
        .and_then(|statements| {
            (!statements.is_empty() && statements.len() == texts.len()).then(|| {
                statements
                    .into_iter()
                    .zip(&texts)
                    .map(|(call, text)| decode_statement(call, text))
                    .collect::<Option<Vec<_>>>()
            })?
        })
        .or_else(|| fan_out(script, &texts))
}

fn item_text(item: &Value) -> Option<&str> {
    match item.get("type").and_then(Value::as_str) {
        Some("input_text" | "output_text" | "text") => item.get("text").and_then(Value::as_str),
        _ => None,
    }
}

fn decode_statement(call: Call, text: &str) -> Option<Decoded> {
    let outcome = match call.name.as_str() {
        "exec_command" | "write_stdin" => chunk_outcome(&serde_json::from_str(text).ok()?)?,
        _ => Outcome::Text(text.to_string()),
    };
    Some(Decoded {
        name: call.name,
        args: call.args,
        outcome,
    })
}

/// `text(await Promise.allSettled([tools.exec_command(literal), ...]))`: the
/// one fan-out shape whose printed array is in call order. A script that
/// prints the chunks itself can print them in any order.
fn fan_out(script: &str, texts: &[&str]) -> Option<Vec<Decoded>> {
    let chars: Vec<char> = without_pragma(script).chars().collect();
    let mut js = Js {
        src: &chars,
        at: 0,
        depth: 0,
    };
    js.keyword("text(")?;
    js.ws();
    js.keyword("await")?;
    js.ws();
    js.keyword("Promise.allSettled(")?;
    js.ws();
    js.keyword("[")?;
    let mut calls = Vec::new();
    loop {
        js.ws();
        let call = js.call()?;
        if call.name != "exec_command" {
            return None;
        }
        calls.push(call);
        js.ws();
        if js.keyword(",").is_none() {
            break;
        }
    }
    js.keyword("]")?;
    js.ws();
    js.keyword(")")?;
    js.ws();
    js.keyword(")")?;
    js.skip(|c| c.is_whitespace() || c == ';');
    if js.at < js.src.len() {
        return None;
    }
    let [text] = texts else { return None };
    let Value::Array(settled) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    if settled.len() != calls.len() {
        return None;
    }
    calls
        .into_iter()
        .zip(settled)
        .map(|(call, entry)| {
            if entry.get("status").and_then(Value::as_str) != Some("fulfilled") {
                return None;
            }
            Some(Decoded {
                name: call.name,
                args: call.args,
                outcome: chunk_outcome(entry.get("value")?)?,
            })
        })
        .collect()
}

fn chunk_outcome(chunk: &Value) -> Option<Outcome> {
    chunk.get("chunk_id")?;
    Some(Outcome::Exited {
        code: chunk.get("exit_code")?.as_i64()?,
        output: chunk.get("output")?.as_str()?.to_string(),
    })
}

#[derive(Debug)]
struct Call {
    name: String,
    args: Value,
}

/// A script that is nothing but `text(await tools.X(literal))` statements.
fn sequence(script: &str) -> Option<Vec<Call>> {
    let chars: Vec<char> = without_pragma(script).chars().collect();
    let mut js = Js {
        src: &chars,
        at: 0,
        depth: 0,
    };
    let mut out = Vec::new();
    loop {
        js.skip(|c| c.is_whitespace() || c == ';');
        if js.at >= js.src.len() {
            return Some(out);
        }
        js.keyword("text(")?;
        js.ws();
        js.keyword("await")?;
        js.ws();
        let call = js.call()?;
        js.ws();
        js.keyword(")")?;
        out.push(call);
    }
}

fn without_pragma(script: &str) -> &str {
    let trimmed = script.trim_start();
    if trimmed.starts_with("// @exec:") {
        trimmed.split_once('\n').map_or("", |(_, rest)| rest)
    } else {
        trimmed
    }
}

/// A cursor over a JavaScript source, reading the literal subset Codex
/// scripts pass to tools.
struct Js<'a> {
    src: &'a [char],
    at: usize,
    /// Open `{`/`[` literals, capped at [`MAX_DEPTH`].
    depth: usize,
}

/// `serde_json`'s own nesting limit: deeper literals are left unread rather
/// than recursed into.
const MAX_DEPTH: usize = 128;

impl Js<'_> {
    fn peek(&self) -> Option<char> {
        self.src.get(self.at).copied()
    }

    fn skip(&mut self, pred: impl Fn(char) -> bool) {
        while self.peek().is_some_and(&pred) {
            self.at += 1;
        }
    }

    fn ws(&mut self) {
        self.skip(char::is_whitespace);
    }

    fn starts_with(&self, word: &str) -> bool {
        word.chars()
            .enumerate()
            .all(|(i, c)| self.src.get(self.at + i) == Some(&c))
    }

    fn keyword(&mut self, word: &str) -> Option<()> {
        self.starts_with(word).then(|| {
            self.at += word.chars().count();
        })
    }

    fn ident(&mut self) -> Option<String> {
        let start = self.at;
        self.skip(is_ident);
        (self.at > start).then(|| self.src[start..self.at].iter().collect())
    }

    /// `tools.NAME(literal?)`.
    fn call(&mut self) -> Option<Call> {
        self.keyword("tools.")?;
        let name = self.ident()?;
        self.ws();
        self.keyword("(")?;
        self.ws();
        let args = if self.peek() == Some(')') {
            Value::Object(Map::new())
        } else {
            self.value()?
        };
        self.ws();
        self.keyword(")")?;
        Some(Call { name, args })
    }

    fn value(&mut self) -> Option<Value> {
        self.ws();
        match self.peek()? {
            q @ ('"' | '\'' | '`') => {
                self.at += 1;
                self.string(q).map(Value::String)
            }
            '{' | '[' if self.depth >= MAX_DEPTH => None,
            '{' => {
                self.depth += 1;
                let object = self.object();
                self.depth -= 1;
                object
            }
            '[' => {
                self.depth += 1;
                let array = self.array();
                self.depth -= 1;
                array
            }
            c if c == '-' || c.is_ascii_digit() => self.number(),
            _ => match self.ident()?.as_str() {
                "true" => Some(Value::Bool(true)),
                "false" => Some(Value::Bool(false)),
                "null" => Some(Value::Null),
                // A variable or expression: its value is not in the source.
                _ => None,
            },
        }
    }

    fn object(&mut self) -> Option<Value> {
        self.keyword("{")?;
        let mut map = Map::new();
        loop {
            self.ws();
            if self.keyword("}").is_some() {
                return Some(Value::Object(map));
            }
            let key = match self.peek()? {
                q @ ('"' | '\'') => {
                    self.at += 1;
                    self.string(q)?
                }
                _ => self.ident()?,
            };
            self.ws();
            self.keyword(":")?;
            let value = self.value()?;
            map.insert(key, value);
            self.ws();
            if self.keyword(",").is_none() {
                self.ws();
                self.keyword("}")?;
                return Some(Value::Object(map));
            }
        }
    }

    fn array(&mut self) -> Option<Value> {
        self.keyword("[")?;
        let mut items = Vec::new();
        loop {
            self.ws();
            if self.keyword("]").is_some() {
                return Some(Value::Array(items));
            }
            items.push(self.value()?);
            self.ws();
            if self.keyword(",").is_none() {
                self.ws();
                self.keyword("]")?;
                return Some(Value::Array(items));
            }
        }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        self.keyword("-");
        while let Some(&c) = self.src.get(self.at) {
            let exponent_sign = c == '-'
                && matches!(
                    self.at.checked_sub(1).and_then(|i| self.src.get(i)),
                    Some('e' | 'E')
                );
            if !(c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '_') || exponent_sign) {
                break;
            }
            self.at += 1;
        }
        let text: String = self.src[start..self.at]
            .iter()
            .filter(|c| **c != '_')
            .collect();
        if let Ok(int) = text.parse::<i64>() {
            Some(Value::Number(int.into()))
        } else {
            Number::from_f64(text.parse::<f64>().ok()?).map(Value::Number)
        }
    }

    /// The body of a string literal opened by `quote` (already consumed).
    /// A template literal with a `${}` substitution has no fixed value.
    fn string(&mut self, quote: char) -> Option<String> {
        let mut out = String::new();
        loop {
            let c = self.peek()?;
            self.at += 1;
            match c {
                _ if c == quote => return Some(out),
                '$' if quote == '`' && self.peek() == Some('{') => return None,
                '\\' => {
                    let e = self.peek()?;
                    self.at += 1;
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'v' => out.push('\u{b}'),
                        '0' => out.push('\0'),
                        // A line continuation contributes nothing.
                        '\n' | '\u{2028}' | '\u{2029}' => {}
                        '\r' if self.peek() == Some('\n') => self.at += 1,
                        '\r' => {}
                        'x' => out.push(self.hex(2)?),
                        'u' => out.push(self.unicode()?),
                        other => out.push(other),
                    }
                }
                _ => out.push(c),
            }
        }
    }

    fn hex(&mut self, digits: usize) -> Option<char> {
        let text: String = self.src.get(self.at..self.at + digits)?.iter().collect();
        self.at += digits;
        char::from_u32(u32::from_str_radix(&text, 16).ok()?)
    }

    fn unicode(&mut self) -> Option<char> {
        if self.keyword("{").is_some() {
            let start = self.at;
            self.skip(|c| c.is_ascii_hexdigit());
            let text: String = self.src[start..self.at].iter().collect();
            self.keyword("}")?;
            return char::from_u32(u32::from_str_radix(&text, 16).ok()?);
        }
        let text: String = self.src.get(self.at..self.at + 4)?.iter().collect();
        self.at += 4;
        let unit = u32::from_str_radix(&text, 16).ok()?;
        if (0xD800..0xDC00).contains(&unit) {
            // A surrogate pair: the low half follows as its own escape.
            self.keyword("\\u")?;
            let low: String = self.src.get(self.at..self.at + 4)?.iter().collect();
            self.at += 4;
            let low = u32::from_str_radix(&low, 16).ok()?;
            char::from_u32(0x10000 + ((unit - 0xD800) << 10) + (low.checked_sub(0xDC00)?))
        } else {
            char::from_u32(unit)
        }
    }
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

/// The `exec` input for these nested calls, one statement each, as Codex
/// writes them: `text(await tools.exec_command({cmd:"ls"}))`.
pub(crate) fn script(calls: &[(&str, &Value)]) -> String {
    match calls {
        [(name, args)] => format!("text(await tools.{name}({}))\n", literal(args)),
        _ => calls.iter().fold(String::new(), |mut out, (name, args)| {
            let _ = writeln!(out, "text(await tools.{name}({}));", literal(args));
            out
        }),
    }
}

/// A JSON value as a JavaScript literal: identifier keys go bare, the way
/// Codex writes its arguments (`{cmd:"ls",max_output_tokens:2000}`).
pub(crate) fn literal(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let fields: Vec<String> = map
                .iter()
                .map(|(key, value)| {
                    let bare = key.chars().next().is_some_and(|c| !c.is_ascii_digit())
                        && key.chars().all(is_ident);
                    let key = if bare {
                        key.clone()
                    } else {
                        Value::String(key.clone()).to_string()
                    };
                    format!("{key}:{}", literal(value))
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(literal).collect::<Vec<_>>().join(",")
        ),
        // JSON strings, numbers and keywords are valid JavaScript as-is.
        other => other.to_string(),
    }
}

/// The status header item: completed or failed, with the wall time.
pub(crate) fn header(failed: bool, wall_seconds: f64) -> Value {
    let status = if failed { FAILED } else { COMPLETED };
    json!({ "type": "input_text", "text": format!("{status}{wall_seconds:.1} seconds\nOutput:\n") })
}

/// An `exec_command` result chunk. `chunk_id` is six hex digits, as Codex
/// mints them; the token count is the output's length in 4-byte tokens,
/// the approximation Codex's own truncation uses.
pub(crate) fn chunk(chunk_id: &str, wall_seconds: f64, exit_code: i64, output: &str) -> Value {
    let text = json!({
        "chunk_id": chunk_id,
        "wall_time_seconds": wall_seconds,
        "exit_code": exit_code,
        "original_token_count": output.len().div_ceil(4),
        "output": output,
    })
    .to_string();
    json!({ "type": "input_text", "text": text })
}

/// A plain text item.
pub(crate) fn text_item(text: &str) -> Value {
    json!({ "type": "input_text", "text": text })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(texts: &[&str]) -> Vec<Value> {
        texts.iter().map(|t| text_item(t)).collect()
    }

    #[test]
    fn single_exec_command_splits_with_its_exit_code() {
        let script =
            "text(await tools.exec_command({cmd:\"git status\",max_output_tokens:2000}))\n";
        let out = items(&[
            "Script completed\nWall time 0.2 seconds\nOutput:\n",
            r#"{"chunk_id":"c20f11","wall_time_seconds":0.1,"exit_code":1,"original_token_count":3,"output":"nope\n"}"#,
        ]);
        let decoded = split(script, &out).unwrap_or_default();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "exec_command");
        assert_eq!(
            decoded[0].args,
            json!({"cmd": "git status", "max_output_tokens": 2000})
        );
        assert_eq!(
            decoded[0].outcome,
            Outcome::Exited {
                code: 1,
                output: "nope\n".into()
            }
        );
    }

    #[test]
    fn statement_sequence_pairs_items_in_order() {
        let script = "text(await tools.exec_command({cmd:\"cat README.md\"}));\ntext(await tools.apply_patch(\"*** Begin Patch\\n*** Add File: a\\n+x\\n*** End Patch\"));\n";
        let out = items(&[
            "Script completed\nWall time 0.2 seconds\nOutput:\n",
            r#"{"chunk_id":"0975e4","wall_time_seconds":0.1,"exit_code":0,"original_token_count":1,"output":"hi\n"}"#,
            "{}",
        ]);
        let decoded = split(script, &out).unwrap_or_default();
        assert_eq!(decoded.len(), 2);
        assert_eq!(
            decoded[1].args,
            Value::String("*** Begin Patch\n*** Add File: a\n+x\n*** End Patch".into())
        );
        assert_eq!(decoded[1].outcome, Outcome::Text("{}".into()));
    }

    #[test]
    fn settled_fan_out_splits_one_chunk_per_call() {
        let script = "text(await Promise.allSettled([tools.exec_command({cmd:\"a\"}),tools.exec_command({cmd:'b'})]))";
        let settled = json!([
            {"status": "fulfilled", "value": {"chunk_id": "1", "exit_code": 0, "output": "A"}},
            {"status": "fulfilled", "value": {"chunk_id": "2", "exit_code": 2, "output": "B"}},
        ])
        .to_string();
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            &settled,
        ]);
        let decoded = split(script, &out).unwrap_or_default();
        assert_eq!(
            decoded
                .iter()
                .map(|d| (d.args.clone(), d.outcome.clone()))
                .collect::<Vec<_>>(),
            vec![
                (
                    json!({"cmd": "a"}),
                    Outcome::Exited {
                        code: 0,
                        output: "A".into()
                    }
                ),
                (
                    json!({"cmd": "b"}),
                    Outcome::Exited {
                        code: 2,
                        output: "B".into()
                    }
                ),
            ]
        );
    }

    #[test]
    fn chunks_the_script_prints_itself_do_not_split() {
        let script = "const [a,b]=await Promise.all([tools.exec_command({cmd:\"x\"}),tools.exec_command({cmd:\"y\"})]); text(b); text(a);";
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            r#"{"chunk_id":"2","exit_code":0,"output":"Y"}"#,
            r#"{"chunk_id":"1","exit_code":0,"output":"X"}"#,
        ]);
        assert_eq!(split(script, &out), None);
    }

    #[test]
    fn a_script_that_hides_the_exit_status_does_not_split() {
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            "boom\n",
        ]);
        let script = "text((await tools.exec_command({cmd:\"false\"})).output)";
        assert_eq!(split(script, &out), None);
    }

    #[test]
    fn a_command_still_running_does_not_split() {
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            r#"{"chunk_id":"1","wall_time_seconds":10.0,"session_id":7,"original_token_count":0,"output":"serving"}"#,
        ]);
        let script = "text(await tools.exec_command({cmd:\"npm run dev\"}))";
        assert_eq!(split(script, &out), None);
    }

    #[test]
    fn an_empty_script_does_not_split() {
        let out = items(&["Script completed\nWall time 0.1 seconds\nOutput:\n"]);
        assert_eq!(split(" ;; ", &out), None);
    }

    #[test]
    fn deeply_nested_literals_are_left_unread() {
        let deep = format!(
            "text(await tools.exec_command({{cmd:\"ls\",x:{}{}}}))",
            "[".repeat(100_000),
            "]".repeat(100_000)
        );
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            r#"{"chunk_id":"1","exit_code":0,"output":"A"}"#,
        ]);
        assert_eq!(split(&deep, &out), None);
    }

    #[test]
    fn a_script_that_failed_before_its_call_does_not_blame_the_call() {
        let out = items(&[
            "Script failed\nWall time 0.1 seconds\nOutput:\n",
            "Script error:\nReferenceError: undefinedFn is not defined",
        ]);
        let script = "const x = undefinedFn(); text(await tools.exec_command({cmd:\"ls\"}))";
        assert_eq!(split(script, &out), None);
    }

    #[test]
    fn computed_arguments_and_substitutions_do_not_split() {
        let out = items(&[
            "Script completed\nWall time 0.1 seconds\nOutput:\n",
            r#"{"chunk_id":"1","exit_code":0,"output":"A"}"#,
        ]);
        assert!(
            split(
                "const c=\"ls\";text(await tools.exec_command({cmd:c}))",
                &out
            )
            .is_none()
        );
        assert!(split("text(await tools.exec_command({cmd:`ls ${d}`}))", &out).is_none());
    }

    #[test]
    fn a_failed_single_call_carries_the_error() {
        let out = items(&[
            "Script failed\nWall time 0.1 seconds\nOutput:\n",
            "Script error:\nexec_command failed: rejected",
        ]);
        let decoded =
            split("text(await tools.exec_command({cmd:\"rm -f x\"}))", &out).unwrap_or_default();
        assert_eq!(
            decoded[0].outcome,
            Outcome::Failed("Script error:\nexec_command failed: rejected".into())
        );
    }

    #[test]
    fn written_scripts_read_back() {
        let args = json!({"cmd": "printf 'a\\n' | \"wc\" -l", "workdir": "/tmp/x"});
        let s = script(&[("exec_command", &args)]);
        assert_eq!(
            s,
            "text(await tools.exec_command({cmd:\"printf 'a\\\\n' | \\\"wc\\\" -l\",workdir:\"/tmp/x\"}))\n"
        );
        let out = vec![header(false, 0.1), chunk("abc123", 0.1, 0, "1\n")];
        let decoded = split(&s, &out).unwrap_or_default();
        assert_eq!(decoded[0].args, args);
    }

    #[test]
    fn every_line_continuation_contributes_nothing() {
        for ending in ["\n", "\r\n", "\r", "\u{2028}"] {
            let s = format!("text(await tools.exec_command({{cmd:\"a\\{ending}b\"}}))\n");
            let out = vec![header(false, 0.1), chunk("abc123", 0.1, 0, "")];
            let decoded = split(&s, &out).unwrap_or_default();
            assert_eq!(decoded[0].args, json!({"cmd": "ab"}), "{ending:?}");
        }
    }

    #[test]
    fn a_negative_exponent_reads_back() {
        let args = json!({"x": 1e-7});
        let s = script(&[("probe", &args)]);
        let out = vec![header(false, 0.1), text_item("ok")];
        assert_eq!(split(&s, &out).unwrap_or_default()[0].args, args);
    }
}
