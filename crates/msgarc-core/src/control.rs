//! The messages of the control channel and the client side of it (`docs/design/daemon.md`).
//!
//! Both ends come from the same build, so the messages are not a public contract.

use serde::{Deserialize, Serialize};

use crate::platform::control::{self, Address, ConnectError};
use crate::store::{LastRun, Stage};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Status,
    Run {
        #[serde(default)]
        stages: Vec<StageName>,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        full: bool,
        #[serde(default)]
        reset_restrictions: bool,
        /// Have the plugins give every stored item its category again.
        #[serde(default)]
        reannotate: bool,
        /// Delete the vectors of the current embedding model and build them again.
        #[serde(default)]
        reembed: bool,
        /// Stream progress and answer when the job ended, instead of when it was queued.
        #[serde(default)]
        wait: bool,
    },
    Stop,
    /// Scores the keyword, semantic and hybrid rankings on an evaluation set, and the vector index
    /// against an exact scan.
    Eval {
        queries: Vec<crate::query::EvalQuery>,
    },
    /// One of the read operations behind the MCP tools.
    Query {
        tool: crate::query::Tool,
        #[serde(default)]
        args: serde_json::Value,
        /// The scope to apply. Without one, the CLI sees everything and stdio MCP gets
        /// `mcp.stdio.default_scope`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default)]
        via: Via,
    },
    /// Removes items or the originals of attachments (ADR 0009). Answered when the removal ended.
    Prune {
        request: Box<crate::prune::Request>,
    },
    /// The attachments of the selected items by group.
    Usage {
        #[serde(default)]
        selector: crate::attachment::Selector,
        by: crate::prune::By,
        limit: u32,
    },
    /// Returns the space of removed rows to the file system.
    Compact,
    /// Attachments and their originals (ADR 0008). Only the CLI asks.
    Attachment {
        command: Box<AttachmentCommand>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AttachmentCommand {
    Find {
        #[serde(default)]
        selector: crate::attachment::Selector,
        #[serde(default)]
        filter: crate::attachment::Filter,
        limit: u32,
    },
    /// Writes the original of the attachment at `pos` of `item` into the folder `dir`.
    Get { item: i64, pos: i64, dir: String },
    Check {
        #[serde(default)]
        selector: crate::attachment::Selector,
    },
}

impl AttachmentCommand {
    /// The name in the audit log.
    pub fn tool(&self) -> &'static str {
        match self {
            AttachmentCommand::Find { .. } => "attachment_find",
            AttachmentCommand::Get { .. } => "attachment_get",
            AttachmentCommand::Check { .. } => "attachment_check",
        }
    }
}

/// The access path of a query, for the scope rules and the audit log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    #[default]
    Cli,
    Stdio,
    Http,
}

impl Via {
    pub fn as_str(self) -> &'static str {
        match self {
            Via::Cli => "cli",
            Via::Stdio => "stdio",
            Via::Http => "http",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageName {
    Ingest,
    Index,
    Embed,
}

impl From<StageName> for Stage {
    fn from(stage: StageName) -> Stage {
        match stage {
            StageName::Ingest => Stage::Ingest,
            StageName::Index => Stage::Index,
            StageName::Embed => Stage::Embed,
        }
    }
}

/// One answer line. A request gets zero or more `Progress` lines and then one final line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Answer {
    Progress {
        progress: ProgressLine,
    },
    Ok {
        ok: monostate::True,
        data: Data,
    },
    Error {
        ok: monostate::False,
        error: ErrorBody,
    },
}

/// `true` and `false` as types, so that the untagged answers cannot be mistaken for each other.
pub mod monostate {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    macro_rules! literal {
        ($name:ident, $value:literal) => {
            #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
            pub struct $name;

            impl Serialize for $name {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.serialize_bool($value)
                }
            }

            impl<'de> Deserialize<'de> for $name {
                fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                    if bool::deserialize(deserializer)? == $value {
                        Ok($name)
                    } else {
                        Err(serde::de::Error::custom(concat!(
                            "expected ",
                            stringify!($value)
                        )))
                    }
                }
            }
        };
    }

    literal!(True, true);
    literal!(False, false);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// `bad_request`, `peer`, `unknown_source`, `stopping`, `failed`, or for queries `bad_argument`,
    /// `not_found` and `unknown_scope`.
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Data {
    Status(Box<Status>),
    Report {
        report: Report,
    },
    Queued {
        queued: bool,
    },
    Stopping {
        stopping: bool,
    },
    /// The answer of a query, as the matching type of `query` serializes it.
    Result {
        result: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressLine {
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub done: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    /// Where MCP over HTTP listens, when it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpLine>,
    /// The state of embedding, when it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<EmbedStatus>,
    pub running: Option<ProgressLine>,
    pub queued: usize,
    pub last: Vec<LastLine>,
    pub next: Vec<NextLine>,
    /// The names of `self_names` that no item of their source has as a sender.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmatched_self_names: Vec<SelfNameLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfNameLine {
    pub source: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbedStatus {
    /// The model of the stored vectors; absent before the embed stage first ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Chunks that may be sent and have no vector of that model.
    pub remaining: i64,
    /// Why semantic search answers `unavailable`, such as a changed model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Chunks per minute in the last embed run that embedded any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_minute: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpLine {
    /// `host:port` as bound.
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastLine {
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub status: String,
    pub trigger: String,
    /// RFC 3339 in local time.
    pub finished_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<i64>,
    /// The `log` records of level `warn` that the plugin of the run wrote.
    #[serde(default)]
    pub warnings: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LastLine {
    pub fn from_run(run: LastRun, tz: &jiff::tz::TimeZone) -> LastLine {
        LastLine {
            stage: run.stage,
            source: run.source,
            status: run.status,
            trigger: run.trigger,
            finished_at: local_time(run.finished_at, tz),
            items: run.items,
            warnings: run.warnings,
            error: run.error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextLine {
    pub entry: String,
    /// RFC 3339 in local time.
    pub at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub ingest: Vec<SourceLine>,
    /// Items the index stage handled; absent when the stage did not run to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed: Option<i64>,
    /// The embed stage, when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embed: Option<EmbedLine>,
    #[serde(default)]
    pub cancelled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmbedLine {
    pub embedded: i64,
    pub skipped: i64,
    pub remaining: i64,
    /// It stopped at `max_runtime_minutes`; the next run goes on.
    #[serde(default)]
    pub limited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLine {
    pub source: String,
    pub items: i64,
    /// The `log` records of level `warn` that the plugin wrote in this run.
    #[serde(default)]
    pub warnings: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Report {
    pub fn failed(&self) -> bool {
        self.cancelled
            || self.ingest.iter().any(|line| line.error.is_some())
            || self.embed.as_ref().is_some_and(|line| line.error.is_some())
    }
}

impl From<&crate::pipeline::RunReport> for Report {
    fn from(report: &crate::pipeline::RunReport) -> Report {
        Report {
            ingest: report
                .ingest
                .iter()
                .map(|(source, outcome)| SourceLine {
                    source: source.clone(),
                    items: outcome.items,
                    warnings: outcome.warnings,
                    error: outcome.error.clone(),
                })
                .collect(),
            indexed: report.indexed,
            embed: report.embed.as_ref().map(|outcome| match outcome {
                Ok(done) => EmbedLine {
                    embedded: done.embedded,
                    skipped: done.skipped,
                    remaining: done.remaining,
                    limited: done.limited,
                    error: None,
                },
                Err(error) => EmbedLine {
                    error: Some(error.clone()),
                    ..EmbedLine::default()
                },
            }),
            cancelled: report.cancelled,
        }
    }
}

/// Milliseconds since the epoch as RFC 3339 in `tz`.
pub fn local_time(ms: i64, tz: &jiff::tz::TimeZone) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts
            .to_zoned_datetime(tz.clone())
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string(),
        Err(_) => ms.to_string(),
    }
}

impl Answer {
    pub fn error(code: &str, message: impl Into<String>) -> Answer {
        Answer::Error {
            ok: monostate::False,
            error: ErrorBody {
                code: code.to_string(),
                message: message.into(),
            },
        }
    }

    pub fn ok(data: Data) -> Answer {
        Answer::Ok {
            ok: monostate::True,
            data,
        }
    }

    pub fn line(&self) -> String {
        serde_json::to_string(self).expect("answers serialize")
    }
}

#[derive(Debug)]
pub enum ClientError {
    /// No daemon answers at the address (IC3).
    NotRunning(Address),
    OtherOwner(Address),
    Io(std::io::Error),
    /// The daemon answered something this build cannot read.
    Garbled(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(address) => write!(
                f,
                "the daemon is not running ({address}); start it with `msgarc start`"
            ),
            ClientError::OtherOwner(address) => {
                write!(f, "{address} belongs to another user; nothing was sent")
            }
            ClientError::Io(error) => write!(f, "control channel: {error}"),
            ClientError::Garbled(line) => {
                write!(f, "the daemon answered something unexpected: {line}")
            }
        }
    }
}

/// Sends `request` and passes every answer line to `on_answer`, the final one last.
pub fn send(request: &Request, on_answer: &mut dyn FnMut(Answer)) -> Result<(), ClientError> {
    send_at(control::address(), request, on_answer)
}

/// `send` to `address`.
pub fn send_at(
    address: Address,
    request: &Request,
    on_answer: &mut dyn FnMut(Answer),
) -> Result<(), ClientError> {
    let mut client = match control::connect(&address) {
        Ok(client) => client,
        Err(ConnectError::NotRunning) => return Err(ClientError::NotRunning(address)),
        Err(ConnectError::OtherOwner) => return Err(ClientError::OtherOwner(address)),
        Err(ConnectError::Io(error)) => return Err(ClientError::Io(error)),
    };
    client
        .send(
            serde_json::to_string(request)
                .expect("requests serialize")
                .as_bytes(),
        )
        .map_err(ClientError::Io)?;
    while let Some(line) = client.read_line().map_err(ClientError::Io)? {
        let answer: Answer =
            serde_json::from_str(&line).map_err(|_| ClientError::Garbled(line.clone()))?;
        let last = !matches!(answer, Answer::Progress { .. });
        on_answer(answer);
        if last {
            return Ok(());
        }
    }
    Err(ClientError::Garbled(
        "the connection closed before the answer".to_string(),
    ))
}

/// Whether a daemon answers at the address.
pub fn reachable() -> bool {
    reachable_at(&control::address())
}

/// Whether a daemon answers a status request at `address`.
///
/// A connection alone is not enough: a daemon takes its address before it opens the archive, and one
/// that then fails accepts connections for a moment without serving them. The daemon serves requests
/// only once it is ready, so this waits while it starts and fails when it exits instead.
pub fn reachable_at(address: &Address) -> bool {
    let mut ready = false;
    let sent = send_at(address.clone(), &Request::Status, &mut |answer| {
        ready = matches!(
            answer,
            Answer::Ok {
                data: Data::Status(_),
                ..
            }
        );
    });
    sent.is_ok() && ready
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn requests_and_answers_round_trip() {
        let run: Request =
            serde_json::from_value(json!({"op": "run", "stages": ["ingest"], "wait": true}))
                .unwrap();
        assert_eq!(
            run,
            Request::Run {
                stages: vec![StageName::Ingest],
                source: None,
                full: false,
                reset_restrictions: false,
                reannotate: false,
                reembed: false,
                wait: true
            }
        );
        assert_eq!(
            serde_json::from_value::<Request>(json!({"op": "status"})).unwrap(),
            Request::Status
        );
        assert!(serde_json::from_value::<Request>(json!({"op": "delete_everything"})).is_err());

        for answer in [
            Answer::ok(Data::Queued { queued: true }),
            Answer::ok(Data::Stopping { stopping: true }),
            Answer::ok(Data::Report {
                report: Report {
                    ingest: vec![],
                    indexed: Some(3),
                    embed: Some(EmbedLine {
                        embedded: 4,
                        remaining: 1,
                        ..EmbedLine::default()
                    }),
                    cancelled: false,
                },
            }),
            Answer::error("peer", "another user"),
            Answer::Progress {
                progress: ProgressLine {
                    stage: "index".into(),
                    source: None,
                    done: 1,
                    total: Some(2),
                },
            },
            Answer::ok(Data::Status(Box::new(Status {
                pid: 7,
                http: Some(HttpLine {
                    address: "127.0.0.1:7801".to_string(),
                    warning: None,
                }),
                embed: Some(EmbedStatus {
                    model_id: Some("m/1024/abcd".to_string()),
                    remaining: 3,
                    problem: None,
                    per_minute: Some(36.5),
                }),
                running: None,
                queued: 0,
                last: vec![],
                next: vec![],
                unmatched_self_names: vec![SelfNameLine {
                    source: "chat-main".to_string(),
                    name: "홍길동".to_string(),
                }],
            }))),
        ] {
            let back: Answer = serde_json::from_str(&answer.line()).unwrap();
            assert_eq!(back, answer);
        }
        assert_eq!(
            serde_json::to_value(Answer::error("peer", "x")).unwrap(),
            json!({"ok": false, "error": {"code": "peer", "message": "x"}})
        );
    }

    /// A daemon takes its address before it opens the archive, and exits if the archive cannot be
    /// opened. In that window it accepts connections but never answers; it must not count as running.
    #[test]
    fn a_listener_that_never_answers_is_not_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let address = crate::platform::testing::control_address(dir.path());
        let (listening, listened) = std::sync::mpsc::channel();
        let at = address.clone();
        // Takes the connection and the request, then closes without an answer. The order comes from
        // the exchange itself, not from a pause.
        let silent = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut listener = control::listen(&at).await.unwrap();
                listening.send(()).unwrap();
                let mut connection = listener.accept().await.unwrap();
                connection.read_request().await.unwrap()
            })
        });
        listened.recv().unwrap();
        assert!(!reachable_at(&address));
        assert!(
            String::from_utf8(silent.join().unwrap())
                .unwrap()
                .contains("status"),
            "a status request was sent"
        );
    }
}
