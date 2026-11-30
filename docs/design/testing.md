# Test strategy

The order is RED → GREEN. The clock and the embedder are injected through traits and replaced with fakes in tests.

| Requirement | Test |
|---|---|
| R1, R2 | Ingest N items with the jsonl plugin and check the count; re-ingest the same input and check that the count is unchanged |
| R3 | Compare the five fields of the ingested items against the input |
| R4 | Table tests for tokenization and query translation + a property test (any substring must match) |
| R5 | Verify the fusion logic with a fake embedder; measure real models with the evaluation harness. Check the request format, retries, and response validation with a fake endpoint |
| R29 | A chunk that contains an item with a restriction not allowed by `embed.clearances` is not included in endpoint requests, and is still found by keyword search |
| R30 | When the fake endpoint's vectors are changed, the embed stage fails and `semantic` becomes `unavailable`. After `--reembed` it returns to `ok` |
| R32 | With a fake endpoint that silently truncates input at N characters and with one that rejects it, the length measurement finds a value near N. If `chunk.max_chars` is larger than that, the embed stage fails and no vectors are stored |
| R33 | A mail sent to Kim with Lee copied is found by `recipient` with Kim's name and not with the sender's; `folder` finds the mails of that folder only; semantic hits meet the same filters |
| R34 | The same mail in a scope without `show_addresses` has recipient names and no `@` anywhere in the answer, and a `recipient` filter by address finds nothing; with the setting the addresses are present and the filter finds it |
| R35 | Attachments are found by source, kind, container, item, sender, folder and period, and by file name, type, size, inline and kept original; a deleted item has none |
| R37 | Removed items lose their text and attachments, leave the index and the chunks, and stay removed when the source sends them again or deletes and sends them |
| R38 | An owned original is discarded when its last attachment in the source is removed, not while another item or an item deleted at the source has it; the copy of another source and a file of the user's stay |
| R39 | A plugin that fails leaves the originals listed; the next removal or ingest of that source deletes them; an original needed again leaves the list unasked |
| R36 | An original is written with the bytes of the source; a changed size or hash, a missing file, a source gone from the configuration and a `ref` that leaves the source's folder write nothing; the name of the file stays inside the folder |
| Vector index | The top 10 after the int8 scan and f32 re-scoring equal the top 10 of an exhaustive f32 comparison. Even in a scope where 90% of the chunks are hidden, 100 visible chunks are filled. After the idle time passes, the index memory is released |
| NFR5 | The requests per minute counted by the fake endpoint do not exceed `requests_per_minute`. When `max_runtime_minutes` has passed, the stage stops and the next run continues. Recent chunks are embedded first |
| Chunking configuration change | After `max_chars` is changed, the next embed stage re-chunks everything, and vectors of chunks with the same content are not requested again |
| R6, R7 | Container boundaries and chronological order; items outside the filter are not included |
| R8, IC2 | The tool list is the same over stdio and HTTP, and a context lookup after a search works. Run once with a 2026-07-28 client and once with a legacy client. The scope filter gives the same result on the legacy path |
| R9, IC1 | SELECT from `v_items` with the system `sqlite3` |
| R10 | For each stage, kill the process in the middle of a batch, rerun, and compare the result with that of an uninterrupted run |
| R11, R16 | With a fake clock: passing a scheduled time, starting up after a missed schedule, the retry interval after a failure |
| R40 | With a fake clock: an entry with an interval runs once per multiple and once for those it missed; an entry with a source ingests that source only; an entry whose source is disabled does not run |
| R41 | A record with a category is stored with it; the same item again with another one, or with none, is stored with that; a category of an unknown class or with a bad name fails the run and keeps what a cursor committed |
| R42 | With a fake plugin: another `annotator` replays every stored item and replaces its category, the same one asks nothing, a new source is not replayed, `--reannotate` asks whatever the `annotator` says; a replay that fails keeps its finished pages and starts again; an answer that breaks the contract fails the run and changes nothing. With real plugin processes: rules in the configuration of `msgarc-plugin-jsonl` reach stored items with no fetch; the mail plugins answer `annotate` as `fetch` stated the same record |
| R43 | A search without `category` leaves `noise` out; with it, only the named categories are found, by keyword and by meaning; a chunk whose item became `noise` is left out before it is chunked again; `noise` is in no chunk and a chunk ends where the category changes |
| R12-R15, IC3 | The daemon survives closing the terminal after `start`; `status`, `run`, `stop`; exit code 3 when there is no daemon. Run on both Win11 and Linux. On Linux, a SIGTERM sent by systemd also stops the daemon the same way as `stop` |
| R17, NFR4 | After adding a jsonl source whose `kind` is `email`, the existing item count and search results are unchanged, and mail items are found with the same tools |
| R18, R19 | An external connection to a loopback bind is refused; startup is refused when HTTP is enabled without a scope that has a token; a request without a token is refused |
| R21 | Ingest by only adding a plugin to the configuration, without rebuilding the host |
| R22 | For each of a broken line, a non-zero exit, a missing `done`, and a no-output timeout, the items received after the last commit are discarded and the failure is recorded |
| R23 | With embedding disabled in the configuration, ingest, index, keyword search, `context`, and MCP work, and the endpoint is not called |
| R24 | A `thread` lookup on the middle item of a three-level reply chain returns both the ancestors and the descendants. An item without a parent returns only itself, without an error |
| Deletion | Running the index stage after a `delete` record removes the item from FTS and from the chunks, and when it arrives again as an `item` it comes back |
| Ordering | Items with the same `ts` that were ingested in reverse order are still returned in `seq` order |
| Cursor | Killing the process at every record boundary of the plugin output and rerunning produces no missing and no duplicate items. The tail segment right before `done` is also stored |
| Full re-ingest | Re-ingesting with `--full` does not change the item count, and items that are no longer visible are not deleted |
| Source identity | Configuring a different plugin or a different `kind` under the same source name makes the ingest refuse |
| Synthetic id | When input with two identical messages at the same time is received in parts split by a cursor aligned to the batch boundary, both are stored |
| Plugin format | For each of non-UTF-8 output, a line over 8MB, an unknown `type`, and a `describe` whose `protocol` is not 2, the ingest is recorded as failed. Unknown fields are ignored |
| Search filters | When `source` and `kind` are given two values, only items that belong to one of the two are returned. A `to` given as a date only includes the items of that day. `sender` matches by substring |
| Container list | `containers` returns in order of most recent activity, and `next_cursor` reads the following pages without gaps |
| Missing id | A nonexistent `item_id` or `container_id` is answered with a tool error, not an empty result |
| Configuration | After a source is changed to `enabled = false` and the daemon is restarted, ingest stops and the existing items are still found by search |
| R25 | Create a local share and check with a `\\localhost\<share>` path. With the plugin input folder, the plugin executable, `data_dir`, and `db` each placed on UNC, ingest and search work. Slash notation and paths longer than 260 characters also work. The path the plugin receives has no `\\?\` prefix |
| Network DB | When the DB is on UNC, no `-shm` file is created, and search responds during ingest |
| C3 | The whole set of tests that are not tied to a platform runs on Win11 and Linux. There is no platform branching outside the `platform` module |
| Remote plugin | A Linux daemon runs the jsonl plugin on Win11 through `ssh` and ingests items with Korean text. If the connection drops, a failure is recorded and no plugin process is left on the remote side |
| R26 | A restricted item appears in none of `search`, `context`, `range`, `containers`, `sources` for a scope that does not allow the restriction. It appears in a scope that allows it. Chunks end where restrictions change, so a hidden item's chunk is left out of semantic search and its unrestricted neighbours are not. Re-ingesting with a restriction added hides the item. Re-ingesting with the restriction removed leaves it hidden unless `--reset-restrictions` is given |
| Authentication | An HTTP request without a token is refused even on loopback. If `anonymous_loopback_scope` is set, it is answered with that scope. The configuration file contains no token plaintext |
| Control channel peer verification | On Linux, a connection from a different uid is refused. On Win11, if a pipe with the same name already exists the daemon does not start, and the CLI does not send requests to a pipe with a different owner |
| Plugin isolation | The plugin process has no environment variables outside the allowlist. An executable that other users can write to is refused |
| Query injection | A query containing FTS5 syntax characters and operators causes no SQLite error, and the operators are searched as ordinary words |
| Limits | A query, a response, and an HTTP body that exceed their limits each behave as the table in [Limits](security.md#limits) specifies |
| Audit log | Each lookup and each authentication failure leaves one line, and the line contains neither an item body nor the query |
| NFR2 | The ingest and index paths send nothing outside. The embed path goes out only to the configured `base_url` |

## Implemented so far

The whole suite passes on Linux and on Win11 (2026-11-28). Unit tests with fakes are in `crates/msgarc-core/src/` next to the code. Tests that run the `msgarc` binary against the real `msgarc-plugin-jsonl` process are in `crates/msgarc-cli/tests/`; their names start with the row they cover. Each test has a daemon of its own, at its own `MSGARC_CONTROL` address, from `tests/common`.

| Row | Where |
|---|---|
| R1, R2, R3 | `pipeline::ingest` tests; `r1_r2_...`, `r3_...` in `phase1.rs` |
| R4, Query injection | `text` table tests, `search` tests including the substring property test; `r4_...` |
| R10, ingest and index stages | `r10_ingest_killed_...` kills the daemon while a plugin holds an open batch. `search::tests::r10_index_stopped_...` stops the index stage from its own progress report after the first batch; a kill in the middle of a batch leaves the same state, because the batch is one transaction |
| R22, Plugin format | `pipeline::ingest` tests with a fake plugin; `r22_...` and `plugin_format_...` with the real process |
| Cursor, Full re-ingest, Source identity, Synthetic id, Deletion | `cursor_...`, `full_reingest_...`, `source_identity_...`, `synthetic_ids_...`, `deletion_...` |
| R17, NFR4 (storage and keyword search only) | `r17_...` |
| R21 | `r21_...`, with a Python script as the plugin |
| Plugin isolation (environment only) | `plugin_isolation_...` |
| R22, process faults | `a_plugin_that_cannot_be_started_...`, `..._closes_its_output_...`, `..._ended_by_a_signal_...` (Unix), `a_describe_answer_...` |
| One writer per archive, merged requests | `a_second_daemon_is_refused_and_identical_requests_are_merged` |
| Control channel and daemon edges | `phase2.rs`: bad requests, a silent client, a client that leaves, stop with queued jobs, SIGTERM and a killed daemon (Unix), sixteen clients at once, no item body in the logs |
| IC3, R12-R15 | `crates/msgarc-cli/tests/phase2.rs`: `ic3_...`, `r12_...` to `r15_...` |
| R11, R16, retries | `daemon::tests` in `msgarc-core`: the daemon runs in the test process with a clock the test sets. The rules themselves are in `scheduler::tests` |
| R40 | `daemon::tests`: `an_interval_entry_...`, `an_entry_with_a_source_...`, `an_entry_whose_source_is_disabled_...`; `scheduler::tests`: `an_interval_...`, `a_failed_interval_run_...`; `config::tests`: `a_schedule_entry_with_an_interval_and_a_source`, `interval_and_source_mistakes_are_reported` |
| R41 | `ingest::tests::an_item_keeps_the_category_...`, `a_category_the_host_cannot_accept_...`; `store::tests::an_item_keeps_its_category_...`, `a_removed_or_deleted_item_...`, `an_archive_of_schema_4_...`; `category::tests` in `msgarc-plugin-mail`; `r41_...` in its `imap.rs` |
| R42 | `ingest::tests`: `another_annotator_...`, `the_replay_hands_the_plugin_the_record_...`, `reannotate_asks_...`, `a_replay_that_fails_...`, `an_annotate_answer_the_host_cannot_accept_...`; `store::tests::stored_items_come_back_...`, `set_category_changes_...`; `categories.rs` in `msgarc-cli`: `r41_r42_r43_...`, `r42_...`; `r42_...` in `imap.rs`, `pop3.rs` and `pst.rs` |
| R43 | `query::tests::r43_...`, `a_line_says_its_category_...`; `query::hybrid_tests::r43_...`; `chunk::tests`: `a_change_of_category_...`, `noise_is_in_no_chunk_...`, `a_stored_chunk_ends_...`; `categories.rs`: `r41_r42_r43_...` |
| Names of protocol 1 | `the_name_restrictions_had_in_protocol_1_is_refused_...` in `phase1.rs`; `store::tests::an_archive_of_schema_5_keeps_its_labels_as_restrictions` |
| R6, R7, R24, Ordering, Search filters, Container list, Missing id | `query::tests` in `msgarc-core`: `r6_...`, `r7_...`, `r24_...`, `items_with_the_same_time_...`, `range_reads_...`, `containers_come_...`, `missing_ids_...` |
| R26 | `query::tests::r26_...`, `a_restriction_that_a_scope_does_not_name_...`, `a_restriction_bit_the_scope_has_not_seen_...` and `containers_are_ordered_and_paged_by_what_the_scope_sees` for all five tools; `r26_stdio_...` and the HTTP token tests in `phase3.rs`. Chunks that end where restrictions change: `query::hybrid_tests::r26_a_hidden_item_...` and `chunk::tests::a_change_of_restrictions_ends_a_chunk` |
| Limits | `query::tests`: `malformed_arguments_...`, `limits_are_clamped_...`, `long_bodies_are_cut_...`, `long_titles_senders_...`; `config::tests::restriction_names`; `http_refuses_...` in `phase3.rs` for the 1 MB body |
| R8, IC2 | `phase3.rs`: `r8_ic2_stdio_new_...` and `r8_ic2_stdio_legacy_...`, search then context with each protocol generation; `r19_http_needs_a_token_...` does the same over HTTP with a legacy client. Claude Code ran it once by hand on each transport and in both modes |
| R18, R19, Authentication | `phase3.rs`: `r18_...` (needs an interface besides loopback; it reports a skip without one), `r19_...`, `a_new_token_...`; `config::tests::r19_...` refuses HTTP without a token |
| R23 | Every Phase 3 test runs without an embedding endpoint; `search` answers `semantic: disabled` |
| R27, Audit log | `phase3.rs`: the three `r27_...` tests; `daemon::tests::refusals_are_logged_...` for the bound on refused-request lines |
| D5 | `phase3.rs`: `d5_...` |
| File permissions, Plugin isolation (executable) | `platform::tests::exposure_...`, `a_group_is_private_...` and `platform::unix::tests::users_whose_primary_group_...`; `phase3.rs`: `the_daemon_refuses_...`, `a_plugin_that_another_user_...` and `a_plugin_linked_...` (Unix) |
| R20 | `crates/msgarc-plugin-mail/tests/imap.rs` runs the IMAP plugin as a process against a fake IMAP server: `r20_a_thread_across_inbox_and_sent_...`, `r20_legacy_charsets_...`, `r20_the_next_run_fetches_only_new_mail_...` (and that only `EXAMINE` and `BODY.PEEK[]` reach the server), `r20_a_renumbered_mailbox_...`; cursor spacing, mailbox order, credentials, plain text beyond loopback and the error paths in the other tests there; `mail::tests` for subjects, quotes, long bodies and dates. `crates/msgarc-plugin-mail/tests/pop3.rs` does the same for the POP3 plugin against a fake POP3 server: `r20_the_maildrop_is_read_...`, `r20_the_next_run_reads_only_new_mail_...` (and that only `USER`, `PASS`, `UIDL`, `RETR` and `QUIT` reach the server), `r20_mail_the_server_let_go_...`, cursor spacing, byte-stuffed lines, the `Received` time, and the error paths. `crates/msgarc-plugin-mail/tests/pst.rs` runs the PST plugin on PST files that pstsmith writes from the same mails: `r20_an_archive_is_read_...`, `r20_a_mail_in_two_files_...` (one id), `r20_a_file_that_did_not_change_...`, cursor spacing and resuming, Deleted Items, an unreadable file, and `--stats` printing counts and no content |
| R5 | `query::hybrid_tests` with a fake endpoint whose vectors follow topic words; `phase4.rs`: `r5_...` through `msgarc mcp`. Real-model numbers in [eval/README.md](../../eval/README.md) |
| R29 | `pipeline::embed::tests::r29_...` for item, plugin and configuration restrictions and for a source gone from the configuration; `phase4.rs`: `r29_...` checks every text the fake endpoint received |
| R30 | `pipeline::embed::tests::r30_...`; `phase4.rs`: `r30_a_changed_model_...` (status and `semantic: unavailable`, then `--reembed`) and `r30_a_daemon_that_starts_...` (the check before the first semantic search) |
| R32 | `embed::tests::r32_...` finds the length of a server that cuts and of one that refuses; `pipeline::embed::tests::r32_...` leaves the stage failed with no vector stored |
| R33 | `query::tests::r33_search_filters_by_recipient_and_folder`, `query::hybrid_tests::r33_semantic_hits_meet_the_recipient_and_folder_filters`, `r33_r34_...` in `phase3.rs` through `msgarc mcp` |
| R34 | `query::tests::r34_a_mail_line_shows_recipient_addresses_only_where_allowed`, `r33_r34_...` in `phase3.rs` with two scopes |
| R35 | `attachment::tests::attachments_are_found_...` and `a_deleted_item_...`; `attachments.rs`: `attachments_are_listed_and_found_...` through the CLI; `store::tests` for the rows, the second ingest and the migration from schema 2 |
| R37 | `store::tests::a_removed_item_keeps_only_...`; `prune::tests::removed_items_free_...` and `a_removal_needs_...`; `prune.rs`: `pruned_items_are_gone_from_search_...` with a full re-ingest |
| R38 | `store::tests::a_removed_original_leaves_its_row_...` and `an_original_of_an_item_deleted_at_the_source_...`; `prune::tests::removed_originals_leave_the_items_...`; `prune.rs`: `pruning_attachments_frees_...`; `imap.rs`: `discard_deletes_the_copies_...` |
| R39 | `prune::tests::what_a_plugin_could_not_delete_...` and `an_original_that_is_needed_again_...`; `prune.rs`: `originals_wait_when_their_plugin_deletes_none_...` |
| Attachment edge cases | `attachment::tests::an_answer_that_breaks_off_...`; `attachments.rs`: `an_empty_original_and_one_of_several_data_lines_...`, `an_answer_that_breaks_the_contract_...` (lines after `done`, bad base64, no `done`, a failing exit, two errors, an unknown type) and `a_plugin_that_hands_out_no_originals_...`; `store::tests::an_archive_of_schema_2_...` with lists that are not readable; `imap.rs`: `a_damaged_copy_is_replaced_...` |
| Removal edge cases | `store::tests::a_removed_original_stays_removed_when_the_mail_changes`; `prune.rs`: `the_words_of_a_removed_item_leave_the_index_...` and `a_request_too_large_for_the_daemon_...` |
| R36 | `attachment::tests::an_original_is_written_only_...` and `a_file_name_stays_inside_...`; `attachments.rs`: `an_original_is_written_to_a_file_...`, `check_reads_every_kept_original_...` and `an_original_needs_its_source_...` with `msgarc-plugin-jsonl`; `imap.rs` and `pop3.rs` of `msgarc-plugin-mail` for the copies the mail plugins keep |
| R10, embed stage | `pipeline::embed::tests::r10_...`: the endpoint goes away after a committed batch, the rerun stores the rest, and the vectors equal those of an uninterrupted run |
| NFR5 | `embed::tests::nfr5_...` for the pacer; `pipeline::embed::tests::nfr5_...` stops at `max_runtime_minutes` with a clock that each request moves on, and the next run goes on; recent chunks first in `every_chunk_is_embedded_once_...` |
| Chunking configuration change | `pipeline::embed::tests::changed_chunk_settings_...` and `a_renamed_container_...`; `pipeline::chunk::tests` for sessions, splits, partial re-chunking, the fingerprint and the length bound |
| Vector index | `search::vector::tests`: the int8 scan with f32 rescoring equals the exact top 10; a scope hiding 90% still gets 100; filters before scoring; `search::semantic::tests` for the idle release, the query cache and the model check that holds no lock during its request. Real vectors: `msgarc eval` reports the agreement |
| R23 | `phase4.rs`: `r23_...` with `[embed] enabled = false`: no request, no chunk, `semantic: disabled` |
| Evaluation harness | `phase4.rs`: `eval_...` for the three rankings and the index agreement; `embed_check_...` for `msgarc embed check` |

The evaluation harness (U3) takes a file that holds queries and the lists of correct item ids, and reports recall@10 and MRR. It is used for choosing a model and for tuning chunk settings.
