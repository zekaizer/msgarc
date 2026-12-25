//! The Jira Data Center source plugin (R51, ADR 0017). `docs/design/plugins.md`, "Jira plugin",
//! describes its configuration, its items and how it reads incrementally.

mod config;
mod fetch;
mod http;
mod item;
mod jira;
mod out;
mod wiki;

use std::io::{BufRead, Write};

use msgarc_protocol::{
    Annotation, Capabilities, Describe, Op, PROTOCOL_VERSION, Record, Request, write,
};
use serde_json::Value;

pub use config::Config;

/// Answers one request. `input` holds the lines after the request line, which only `annotate`
/// reads. The configuration is checked first, so a bad one fails every op.
pub fn serve(
    request: Request<Value>,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<(), String> {
    let config = Config::parse(request.config)?;
    match request.op {
        Op::Describe => write(&mut output, &describe(&config)),
        Op::Fetch => {
            let resume = fetch::resume(request.cursor, &config.scope())?;
            let mut jira = http::Http::connect(
                &config,
                |name| request.secrets.var(name),
                ureq::Proxy::try_from_env(),
            )?;
            // A server may send the token back: no `log` record and no error message holds it.
            let mut out = out::Out::new(output).hiding(jira.token());
            fetch::run(
                &mut jira,
                &mut fetch::ThreadSleeper,
                &config,
                resume,
                &mut out,
            )
            .map_err(|message| out.hide(&message))?;
            out.record(&Record::<Value>::Done)
        }
        Op::Annotate => annotate(input, &mut output),
        Op::Attachment | Op::Discard => {
            Err("this plugin keeps no originals of attachments".to_string())
        }
        Op::Read => Err("this plugin reads no text again".to_string()),
    }
}

/// Needs no network and no secret.
fn describe(config: &Config) -> Describe {
    Describe {
        protocol: PROTOCOL_VERSION,
        name: "jira".to_string(),
        kind: "issue".to_string(),
        restrictions: config.restrictions.clone(),
        capabilities: Capabilities {
            incremental: true,
            deletes: false,
            attachments: false,
            discard: false,
            annotate: true,
            read: false,
        },
        annotator: Some(item::ANNOTATOR.to_string()),
    }
}

/// The category of every stored item in `input`, from its id alone, then `done`.
fn annotate(input: impl BufRead, out: &mut impl Write) -> Result<(), String> {
    for line in input.lines() {
        let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
        let record: Record<Value> =
            serde_json::from_str(&line).map_err(|e| format!("a stored item is not valid: {e}"))?;
        let Record::Item(item) = record else {
            return Err("annotate takes item lines only".to_string());
        };
        let category = item::category(&item.id);
        write(
            out,
            &Annotation::Category {
                id: item.id,
                aliases: Vec::new(),
                category,
            },
        )?;
    }
    write(out, &Annotation::Done)
}
