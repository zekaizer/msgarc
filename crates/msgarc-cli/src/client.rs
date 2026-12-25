//! Requests to the daemon over the control channel, and the exit code each way of failing to get an
//! answer gives: 2 for a request the daemon would refuse or a bad argument, 3 when it is not running.

use std::process::ExitCode;

use msgarc_core::control::{self, Answer, ClientError, Data, Request};
use msgarc_core::{Error, platform, query};

use crate::output::printable;

const NOT_RUNNING: u8 = 3;

/// Sends a request to the daemon. A daemon that is not running gives exit code 3 (IC3).
pub(crate) fn call(
    request: &Request,
    on_answer: &mut dyn FnMut(Answer) -> Result<(), Error>,
) -> Result<Option<ExitCode>, Error> {
    // The daemon reads one request line of limited length and answers a longer one with bad_request.
    let size = serde_json::to_string(request)
        .expect("a request serializes")
        .len();
    if size >= platform::control::MAX_REQUEST_BYTES {
        eprintln!(
            "error: the request is too large for the daemon ({size} bytes, at most {}); name fewer ids or select by conditions",
            platform::control::MAX_REQUEST_BYTES
        );
        return Ok(Some(ExitCode::from(2)));
    }
    let mut failure = None;
    let sent = control::send(request, &mut |answer| {
        if failure.is_none() {
            failure = on_answer(answer).err();
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }
    match sent {
        Ok(()) => Ok(None),
        Err(error @ ClientError::NotRunning(_)) => {
            eprintln!("{error}");
            Ok(Some(ExitCode::from(NOT_RUNNING)))
        }
        Err(error) => {
            // A garbled answer is quoted, and the answer may hold what a plugin wrote.
            eprintln!("error: {}", printable(&error.to_string()));
            Ok(Some(ExitCode::FAILURE))
        }
    }
}

/// Sends a request that is answered with one result and hands it to `print`. A bad argument exits
/// with 2, any other error with 1.
pub(crate) fn ask_result(
    request: &Request,
    mut print: impl FnMut(serde_json::Value) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let mut code = ExitCode::SUCCESS;
    let sent = call(request, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Result { result },
                ..
            } => print(result)?,
            Answer::Error { error, .. } => {
                eprintln!("error: {}", printable(&error.message));
                code = if error.code == "bad_argument" {
                    ExitCode::from(2)
                } else {
                    ExitCode::FAILURE
                };
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(sent.unwrap_or(code))
}

/// Sends one unrestricted query to the daemon and hands its result to `print`. A bad argument exits
/// with 2, any other error with 1.
pub(crate) fn ask<A: serde::Serialize, R: serde::de::DeserializeOwned>(
    tool: query::Tool,
    args: &A,
    mut print: impl FnMut(R) -> Result<(), Error>,
) -> Result<ExitCode, Error> {
    let request = Request::Query {
        tool,
        args: serde_json::to_value(args).expect("arguments serialize"),
        scope: None,
        via: control::Via::Cli,
    };
    let mut code = ExitCode::SUCCESS;
    let sent = call(&request, &mut |answer| {
        match answer {
            Answer::Ok {
                data: Data::Result { result },
                ..
            } => {
                let result = serde_json::from_value(result)
                    .map_err(|e| Error::Config(format!("the daemon answered: {e}")))?;
                print(result)?;
            }
            Answer::Error { error, .. } => {
                eprintln!("error: {}", printable(&error.message));
                code = if error.code == "bad_argument" {
                    ExitCode::from(2)
                } else {
                    ExitCode::FAILURE
                };
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(sent.unwrap_or(code))
}
