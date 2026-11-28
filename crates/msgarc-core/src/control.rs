//! The messages of the control channel and the client side of it (`docs/design/daemon.md`).
//!
//! Both ends come from the same build, so the messages are not a public contract.

use serde::{Deserialize, Serialize};

use crate::platform::control::{self, Address, ConnectError};
use crate::store::{LastRun, Stage};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        reset_labels: bool,
        /// Stream progress and answer when the job ended, instead of when it was queued.
        #[serde(default)]
        wait: bool,
    },
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageName {
    Ingest,
    Index,
}

impl From<StageName> for Stage {
    fn from(stage: StageName) -> Stage {
        match stage {
            StageName::Ingest => Stage::Ingest,
            StageName::Index => Stage::Index,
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
    /// `bad_request`, `peer`, `unknown_source`, `stopping` or `failed`.
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Data {
    Status(Status),
    Report { report: Report },
    Queued { queued: bool },
    Stopping { stopping: bool },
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub running: Option<ProgressLine>,
    pub queued: usize,
    pub last: Vec<LastLine>,
    pub next: Vec<NextLine>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LastLine {
    pub fn from_run(run: LastRun) -> LastLine {
        LastLine {
            stage: run.stage,
            source: run.source,
            status: run.status,
            trigger: run.trigger,
            finished_at: local_time(run.finished_at),
            items: run.items,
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
    #[serde(default)]
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLine {
    pub source: String,
    pub items: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Report {
    pub fn failed(&self) -> bool {
        self.cancelled || self.ingest.iter().any(|line| line.error.is_some())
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
                    error: outcome.error.clone(),
                })
                .collect(),
            indexed: report.indexed,
            cancelled: report.cancelled,
        }
    }
}

/// Milliseconds since the epoch as RFC 3339 in the system time zone.
pub fn local_time(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts
            .to_zoned_datetime(jiff::tz::TimeZone::system())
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
    let address = control::address();
    let mut client = match control::connect(&address) {
        Ok(client) => client,
        Err(ConnectError::NotRunning) => return Err(ClientError::NotRunning(address)),
        Err(ConnectError::OtherOwner) => return Err(ClientError::OtherOwner(address)),
        Err(ConnectError::Io(error)) => return Err(ClientError::Io(error)),
    };
    client
        .send(&serde_json::to_string(request).expect("requests serialize"))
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
    control::connect(&control::address()).is_ok()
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
                reset_labels: false,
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
            Answer::ok(Data::Status(Status {
                pid: 7,
                running: None,
                queued: 0,
                last: vec![],
                next: vec![],
            })),
        ] {
            let back: Answer = serde_json::from_str(&answer.line()).unwrap();
            assert_eq!(back, answer);
        }
        assert_eq!(
            serde_json::to_value(Answer::error("peer", "x")).unwrap(),
            json!({"ok": false, "error": {"code": "peer", "message": "x"}})
        );
    }
}
