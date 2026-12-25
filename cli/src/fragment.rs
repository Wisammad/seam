use seam_lib::{Common, Span, Transcript};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanReq {
    start: Option<usize>,
    end: Option<usize>,
}

#[must_use]
pub fn parse_ref(input: &str) -> (&str, Option<SpanReq>) {
    match input.rfind('#') {
        None => (input, None),
        Some(pos) => {
            let (source, suffix) = (&input[..pos], &input[pos + 1..]);
            match (source.is_empty(), parse_range(suffix)) {
                (true, _) | (false, None) => (input, None),
                (false, Some(req)) => (source, Some(req)),
            }
        }
    }
}

pub(crate) fn parse_range(s: &str) -> Option<SpanReq> {
    #[allow(clippy::option_option)]
    fn bound(t: &str) -> Option<Option<usize>> {
        match t {
            "" => Some(None),
            digits if digits.bytes().all(|b| b.is_ascii_digit()) => digits.parse().ok().map(Some),
            _ => None,
        }
    }

    match s.split_once('-') {
        None => bound(s)?.map(|n| SpanReq {
            start: Some(n),
            end: Some(n),
        }),
        Some(("", "")) => None,
        Some((a, b)) => Some(SpanReq {
            start: bound(a)?,
            end: bound(b)?,
        }),
    }
}

impl SpanReq {
    /// # Errors
    /// When the range is empty, inverted, or past `len`; the message carries
    /// the user-facing 1-based numbers.
    pub fn resolve(&self, len: usize) -> Result<Span, String> {
        if self.start == Some(0) || self.end == Some(0) {
            return Err(format!("message numbers are 1-based — `#{self}` has a 0"));
        }
        if len == 0 {
            return Err("the session has 0 messages".to_string());
        }
        let start = self.start.unwrap_or(1);
        let end = self.end.unwrap_or(len);
        match (start, end) {
            (s, e) if s > e => Err(format!("range `#{self}` is inverted")),
            (_, e) if e > len => Err(format!(
                "range `#{self}` is out of bounds — the session has {len} message{}",
                if len == 1 { "" } else { "s" }
            )),
            (s, e) => Ok(Span(s - 1..e)),
        }
    }
}

impl std::fmt::Display for SpanReq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.start, self.end) {
            (Some(a), Some(b)) if a == b => write!(f, "{a}"),
            (a, b) => {
                if let Some(a) = a {
                    write!(f, "{a}")?;
                }
                write!(f, "-")?;
                if let Some(b) = b {
                    write!(f, "{b}")?;
                }
                Ok(())
            }
        }
    }
}

#[must_use]
pub fn format_span(span: &Span) -> String {
    match span.0.len() {
        1 => format!("#{}", span.0.start + 1),
        _ => format!("#{}-{}", span.0.start + 1, span.0.end),
    }
}

#[must_use]
pub fn format_spans(spans: &[Span]) -> String {
    spans.iter().map(format_span).collect::<Vec<_>>().join(", ")
}

/// # Errors
/// When `req` doesn't resolve against the transcript, or the range cuts a
/// tool call away from its result — the sliced session would confuse the
/// harness it's continued in; the message suggests the nearest valid range.
pub fn sliced(common: &Transcript<Common>, req: &SpanReq) -> Result<Transcript<Common>, String> {
    let span = req.resolve(common.body.len())?;
    common.crop(&span).map_err(|error| match error {
        seam_lib::CropError::SplitToolPair { nearest, .. } => format!(
            "range {} cuts a tool call away from its result — nearest valid range is {}",
            format_span(&span),
            format_span(&nearest)
        ),
        seam_lib::CropError::InvalidRange { .. } | seam_lib::CropError::AmbiguousToolId { .. } => {
            error.to_string()
        }
    })
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use seam_lib::common::{Block, Message, Meta, Role, Tool, ToolOutput};

    use super::*;

    fn req(start: Option<usize>, end: Option<usize>) -> SpanReq {
        SpanReq { start, end }
    }

    #[test]
    fn parse_ref_splits_range_suffixes() {
        assert_eq!(parse_ref("abc#1-10"), ("abc", Some(req(Some(1), Some(10)))));
        assert_eq!(parse_ref("abc#7"), ("abc", Some(req(Some(7), Some(7)))));
        assert_eq!(parse_ref("abc#5-"), ("abc", Some(req(Some(5), None))));
        assert_eq!(parse_ref("abc#-10"), ("abc", Some(req(None, Some(10)))));
        assert_eq!(
            parse_ref("Fix the parser #2#3-9"),
            ("Fix the parser #2", Some(req(Some(3), Some(9))))
        );
    }

    #[test]
    fn parse_ref_leaves_non_ranges_alone() {
        assert_eq!(parse_ref("abc"), ("abc", None));
        assert_eq!(parse_ref("abc#"), ("abc#", None));
        assert_eq!(parse_ref("abc#-"), ("abc#-", None));
        assert_eq!(parse_ref("title#anchor"), ("title#anchor", None));
        assert_eq!(parse_ref("abc#1x"), ("abc#1x", None));
        assert_eq!(parse_ref("#7"), ("#7", None));
    }

    #[test]
    fn resolve_converts_one_based_inclusive_to_span() {
        assert_eq!(req(Some(1), Some(10)).resolve(20).unwrap(), Span(0..10));
        assert_eq!(req(Some(7), Some(7)).resolve(20).unwrap(), Span(6..7));
        assert_eq!(req(Some(5), None).resolve(20).unwrap(), Span(4..20));
        assert_eq!(req(None, Some(10)).resolve(20).unwrap(), Span(0..10));
        assert!(req(Some(0), Some(3)).resolve(20).is_err());
        assert!(req(Some(9), Some(3)).resolve(20).is_err());
        assert!(req(Some(1), Some(21)).resolve(20).is_err());
        assert_eq!(
            req(None, None).resolve(0).unwrap_err(),
            "the session has 0 messages"
        );
        assert_eq!(
            req(Some(1), None).resolve(0).unwrap_err(),
            "the session has 0 messages"
        );
    }

    #[test]
    fn errors_carry_the_request_as_written() {
        let err = req(Some(5), None).resolve(3).unwrap_err();
        assert!(err.contains("`#5-`"), "got: {err}");
        let err = req(None, Some(9)).resolve(3).unwrap_err();
        assert!(err.contains("`#-9`"), "got: {err}");
        let err = req(Some(4), Some(4)).resolve(3).unwrap_err();
        assert!(err.contains("`#4`"), "got: {err}");
    }

    fn message(role: Role, content: Vec<Block>) -> Message {
        Message {
            role,
            content,
            timestamp: DateTime::<Utc>::UNIX_EPOCH,
            model: None,
            stop_reason: None,
            usage: None,
        }
    }

    fn tool_use(id: &str) -> Block {
        Block::ToolUse {
            id: id.into(),
            tool: Tool::Raw {
                tool_name: "x".into(),
                input: serde_json::json!({}),
            },
        }
    }

    fn tool_result(id: &str) -> Block {
        Block::ToolResult {
            tool_use_id: id.into(),
            content: ToolOutput::Text("ok".into()),
            is_error: false,
        }
    }

    fn text(t: &str) -> Block {
        Block::Text { text: t.into() }
    }

    fn body() -> Vec<Message> {
        vec![
            message(Role::User, vec![text("q")]),
            message(Role::Assistant, vec![tool_use("a")]),
            message(Role::User, vec![tool_result("a")]),
            message(Role::Assistant, vec![text("done")]),
            message(Role::User, vec![text("thanks")]),
        ]
    }

    fn crop(body: &[Message], span: &Span) -> Result<Transcript<Common>, String> {
        Transcript::new(
            Meta {
                id: "test".into(),
                timestamp: DateTime::<Utc>::UNIX_EPOCH,
                cwd: None,
                git_branch: None,
                title: None,
                cli_version: None,
                model: None,
                lineage: None,
            },
            body.to_vec(),
        )
        .crop(span)
        .map_err(|error| {
            let suggestion = error
                .nearest_valid_span()
                .map(format_span)
                .unwrap_or_default();
            format!("{error} {suggestion}")
        })
    }

    #[test]
    fn pairing_accepts_clean_and_rejects_cut_ranges() {
        let body = body();
        assert!(crop(&body, &Span(0..5)).is_ok());
        assert!(crop(&body, &Span(3..5)).is_ok());
        assert!(crop(&body, &Span(1..3)).is_ok());

        let err = crop(&body, &Span(0..2)).unwrap_err();
        assert!(err.contains("#1-3"), "got: {err}");
        let err = crop(&body, &Span(2..5)).unwrap_err();
        assert!(err.contains("#2-5"), "got: {err}");
    }

    #[test]
    fn pairing_ignores_dangling_calls_in_the_source_session() {
        let mut body = body();
        body.push(message(Role::Assistant, vec![tool_use("b")]));
        assert!(crop(&body, &Span(3..6)).is_ok());
        assert!(crop(&body, &Span(0..6)).is_ok());
    }
}
