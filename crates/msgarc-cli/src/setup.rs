//! The subcommands that check or extend the configuration in this process, without the daemon: HTTP
//! tokens, the source plugins and the embedding endpoint.

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use msgarc_core::Error;
use msgarc_core::plugin::{Plugin, ProcessPlugin, Record};

use crate::args::{EmbedCommand, PluginCommand, TokenCommand};
use crate::load_config;
use crate::output::printable;

pub(crate) fn token(command: TokenCommand) -> Result<ExitCode, Error> {
    let TokenCommand::New { scope } = command;
    if !msgarc_core::config::is_restriction_name(&scope) {
        eprintln!(
            "error: {scope:?} is not a scope name (at most 32 lowercase letters, digits, - and _)"
        );
        return Ok(ExitCode::from(2));
    }
    let (token, hash) = msgarc_core::mcp::new_token()?;
    out!("token: {token}");
    out!("");
    out!("Put this line in the [[mcp.scope]] named {scope:?} of the configuration:");
    out!("token_sha256 = \"{hash}\"");
    out!("");
    out!("The token is shown only now. MCP clients send it as the header");
    out!("Authorization: Bearer <token>");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn embed(command: EmbedCommand) -> Result<ExitCode, Error> {
    let EmbedCommand::Check = command;
    let config = load_config()?;
    let Some(settings) = &config.embed else {
        eprintln!("error: embedding is off; add [embed] to the configuration");
        return Ok(ExitCode::FAILURE);
    };
    let embedder = msgarc_core::embed::Embedder::from_config(settings)?;
    out!(
        "endpoint: {}/embeddings, model {}",
        settings.base_url,
        settings.model
    );
    let found = match msgarc_core::embed::check(
        &embedder,
        msgarc_core::pipeline::embed::PROBE_UPPER,
        config.chunk.max_chars,
        settings.batch_size,
        settings.timeout,
    ) {
        Ok(found) => found,
        Err(error) => {
            eprintln!("error: {error}");
            return Ok(ExitCode::FAILURE);
        }
    };
    let needed = config.chunk.max_chars
        + msgarc_core::pipeline::embed::HEADER_ALLOWANCE
        + settings.doc_prefix.chars().count();
    out!("model_id: {}", found.model_id);
    out!("dimension: {}", found.dim);
    out!("input read to its end: {} characters", found.input_chars);
    out!(
        "batch limit: {}{}",
        found.batch_limit,
        if found.batch_limit == msgarc_core::embed::MAX_PROBE_BATCH {
            " or more"
        } else {
            ""
        }
    );
    out!(
        "throughput: {:.1} chunks of {} characters per second, {} per batch",
        found.chunks_per_second,
        config.chunk.max_chars,
        settings.batch_size
    );
    out!(
        "reproducibility: cosine {:.4} between a text alone and in a batch",
        found.reproducibility
    );
    if needed > found.input_chars {
        out!(
            "problem: chunk.max_chars {} and {} header characters need {needed}; lower chunk.max_chars",
            config.chunk.max_chars,
            msgarc_core::pipeline::embed::HEADER_ALLOWANCE
        );
        return Ok(ExitCode::FAILURE);
    }
    if found.reproducibility < msgarc_core::pipeline::embed::SAME_MODEL {
        out!("problem: the endpoint is less reproducible than the model change check assumes");
        return Ok(ExitCode::FAILURE);
    }
    out!("ok: chunks of {needed} characters with their header fit");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn plugin(command: PluginCommand) -> Result<ExitCode, Error> {
    match command {
        PluginCommand::List => {
            let config = load_config()?;
            for source in &config.sources {
                let state = if source.enabled {
                    "enabled"
                } else {
                    "disabled"
                };
                out!(
                    "{}\t{state}\t{} {}",
                    source.name,
                    source.plugin.display(),
                    source.args.join(" ")
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCommand::Protocol => {
            write!(
                std::io::stdout().lock(),
                "{}",
                msgarc_protocol::SPECIFICATION
            )
            .map_err(|e| Error::Io("writing to standard output".to_string(), e))?;
            Ok(ExitCode::SUCCESS)
        }
        PluginCommand::Check { name, fetch } => {
            // The data folder, the logs and the state the plugin writes are private, as under the daemon.
            msgarc_core::platform::restrict_new_files();
            let config = load_config()?;
            let source = config
                .sources
                .iter()
                .find(|source| source.name == name)
                .ok_or_else(|| Error::Config(format!("there is no source named {name:?}")))?;
            let describe = match ProcessPlugin::for_source(&config, source)?.describe() {
                Ok(describe) => describe,
                Err(error) => return plugin_failed(&error),
            };
            out!(
                "plugin {} (protocol {})",
                printable(&describe.name),
                describe.protocol
            );
            out!("kind {}", printable(&describe.kind));
            out!(
                "restrictions {}",
                printable(&describe.restrictions.join(" "))
            );
            let capabilities = describe.capabilities;
            for (name, declared) in [
                ("incremental", capabilities.incremental),
                ("deletes", capabilities.deletes),
                ("attachments", capabilities.attachments),
                ("discard", capabilities.discard),
                ("annotate", capabilities.annotate),
                ("read", capabilities.read),
            ] {
                out!("{name} {declared}");
            }
            out!(
                "annotator {}",
                describe
                    .annotator
                    .as_deref()
                    .map_or("-".to_string(), printable)
            );
            if fetch {
                // The first cursor proves a batch that the host would commit; reading on could take
                // hours for a mail account.
                let stop = AtomicBool::new(false);
                let plugin = ProcessPlugin::for_source(&config, source)?.cancelled_by(&stop);
                let started = Instant::now();
                let (mut items, mut deletes) = (0u64, 0u64);
                let fetched = plugin.fetch(None, &mut |record| {
                    if !stop.load(Ordering::Relaxed) {
                        match record {
                            Record::Item(_) => items += 1,
                            Record::Delete { .. } => deletes += 1,
                            Record::Cursor { .. } => stop.store(true, Ordering::Relaxed),
                            _ => {}
                        }
                    }
                    Ok(())
                });
                let end = match fetched {
                    Ok(()) if stop.load(Ordering::Relaxed) => "the first cursor",
                    Ok(()) => "done",
                    Err(Error::Cancelled) => "the first cursor",
                    Err(error) => return plugin_failed(&error),
                };
                out!(
                    "fetch: {items} items, {deletes} deletes, to {end} in {:.1} s",
                    started.elapsed().as_secs_f64()
                );
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// An error of the plugin of `plugin check`, which may quote what the plugin wrote: printed as the
/// errors of the daemon are.
fn plugin_failed(error: &Error) -> Result<ExitCode, Error> {
    eprintln!("error: {}", printable(&error.to_string()));
    Ok(ExitCode::FAILURE)
}
