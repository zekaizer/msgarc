//! The Jira Data Center source plugin (R51, ADR 0017): answers the host's request on stdin with
//! protocol v2.

fn main() {
    // `stdin().lock()` shares the buffer `request()` read from, so annotate loses no item line.
    let result = msgarc_protocol::request().and_then(|request| {
        msgarc_plugin_jira::serve(request, std::io::stdin().lock(), std::io::stdout().lock())
    });
    if let Err(message) = result {
        eprintln!("msgarc-plugin-jira: {message}");
        std::process::exit(1);
    }
}
