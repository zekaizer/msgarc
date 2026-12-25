//! The ingest stage: one run of one source's plugin into `items` (`docs/design/plugins.md`).

use super::{Job, Progress};
use crate::clock::Clock;
use crate::config::is_restriction_name;
use crate::plugin::{Describe, Item, Plugin, PluginError, Record, Value};
use crate::store::{JobStatus, NewItem, NewReaction, SourceRow, Stage, Store, Tx, Upsert};
use crate::text::{TOKENIZER_VERSION, body_tokens, index_tokens};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestOptions {
    /// Ignore the stored cursor for this run.
    pub full: bool,
    /// Replace the restrictions that plugins attached with what this run declares, instead of only adding.
    pub reset_restrictions: bool,
    /// Have the plugin give every stored item its category again, whatever its `annotator` says.
    pub reannotate: bool,
}

/// How a run ended. A plugin failure is a result, not an error: it is recorded and other sources go on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Item records that were committed.
    pub items: i64,
    /// The `log` records of level `warn` that the plugin wrote, also in a part that was discarded.
    pub warnings: i64,
    /// Set when the run failed. Everything received after the last commit was discarded.
    pub error: Option<String>,
}

/// Runs the plugin of the source `name` once and records the run in `job_runs`.
pub fn ingest_source(
    store: &Store,
    clock: &dyn Clock,
    name: &str,
    plugin: &dyn Plugin,
    options: IngestOptions,
    job: &Job<'_>,
) -> Result<IngestReport> {
    recorded(store, clock, name, job, |id, report| {
        let known = store.source(name)?;
        if known.as_ref().is_some_and(|known| known.cold_no.is_some()) {
            return Err(Error::Config(format!(
                "source {name:?} is cold: its items are in an index file of their own; set cold = true again or use another name"
            )));
        }
        let describe = described(plugin, job)?;
        run(
            store,
            clock,
            name,
            known,
            plugin,
            &describe,
            options,
            (id, job),
            report,
        )
    })
}

/// Records what `work` does as an ingest run of the source `name` in `job_runs` of `archive`. `work`
/// gets the id of the run.
pub(crate) fn recorded(
    archive: &Store,
    clock: &dyn Clock,
    name: &str,
    job: &Job<'_>,
    work: impl FnOnce(i64, &mut IngestReport) -> Result<()>,
) -> Result<IngestReport> {
    let id = archive.start_job(
        Stage::Ingest,
        archive.source(name)?.map(|source| source.id),
        job.trigger,
        clock.now_ms(),
    )?;
    let mut report = IngestReport::default();
    let outcome = work(id, &mut report);
    let status = match &outcome {
        Ok(()) => JobStatus::Ok,
        Err(Error::Cancelled) => JobStatus::Cancelled,
        Err(_) => JobStatus::Failed,
    };
    report.error = outcome.err().map(|error| error.to_string());
    archive.finish_job(
        id,
        status,
        report.items,
        report.warnings,
        report.error.as_deref(),
        clock.now_ms(),
    )?;
    Ok(report)
}

fn invalid(reason: String) -> Error {
    Error::Plugin(PluginError::Invalid(reason))
}

/// The answer of the plugin to `describe`, checked, unless the job was cancelled.
pub(crate) fn described(plugin: &dyn Plugin, job: &Job<'_>) -> Result<Describe> {
    job.check()?;
    let describe = plugin.describe()?;
    check_describe(&describe)?;
    Ok(describe)
}

/// Runs the plugin, whose answer [`described`] gave as `describe`, into `store`, the archive or the
/// index file of a cold source. The run `id` is one of the archive: only there a source that the run
/// creates is set as its source.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    store: &Store,
    clock: &dyn Clock,
    name: &str,
    known: Option<SourceRow>,
    plugin: &dyn Plugin,
    describe: &Describe,
    options: IngestOptions,
    (id, job): (i64, &Job<'_>),
    report: &mut IngestReport,
) -> Result<()> {
    let new = known.is_none();
    let mut source = match known {
        Some(source) if source.plugin == describe.name && source.kind == describe.kind => source,
        Some(source) => {
            return Err(invalid(format!(
                "the source was created with plugin {:?} of kind {:?}, and now answers as {:?} of kind {:?}",
                source.plugin, source.kind, describe.name, describe.kind
            )));
        }
        None => {
            let source =
                store.create_source(name, &describe.kind, &describe.name, clock.now_ms())?;
            if !store.is_cold() {
                store.set_job_source(id, source.id)?;
            }
            source
        }
    };

    let tx = store.begin()?;
    tx.set_source_restrictions(
        source.id,
        tx.restriction_mask(&describe.restrictions)?,
        options.reset_restrictions,
    )?;
    if store.is_cold() {
        // Neither the index nor the categories can be made again without the texts, so that new
        // rules read the source from the start. The cursor goes with the old rules: a run that
        // stops early goes on from its own.
        let version = TOKENIZER_VERSION.to_string();
        let indexed = store.meta("tokenizer_version")?;
        if indexed.as_deref() != Some(version.as_str()) {
            tx.reset_fts()?;
            tx.set_meta("tokenizer_version", &version)?;
        }
        if !new
            && (options.reannotate
                || describe.annotator != source.annotator
                || indexed.as_deref() != Some(version.as_str()))
        {
            tx.clear_cursor(source.id)?;
            source.cursor = None;
        }
        tx.set_annotator(source.id, describe.annotator.as_deref())?;
    }
    tx.commit()?;

    let cursor: Option<Value> = match &source.cursor {
        Some(stored) if !options.full => Some(
            serde_json::from_str(stored)
                .map_err(|e| invalid(format!("the stored cursor is not JSON: {e}")))?,
        ),
        _ => None,
    };

    // One transaction spans the records between two commit points; dropping it discards them.
    let mut tx = Some(store.begin()?);
    let mut pending = 0;
    let mut received = 0;
    plugin.fetch(cursor.as_ref(), &mut |record| {
        job.check()?;
        let open = tx.as_ref().expect("a transaction is open between records");
        match record {
            Record::Item(item) => {
                let item = new_item(open, *item)?;
                if store.is_cold() && item.reference.is_none() {
                    return Err(invalid(format!(
                        "item {:?} has no ref, which a cold source needs to read its text again",
                        item.src_item_id
                    )));
                }
                let stored =
                    open.upsert_item(source.id, &item, clock.now_ms(), options.reset_restrictions)?;
                // An item the user removed is not stored again, so it is not counted (ADR 0009).
                if stored != Upsert::Removed {
                    if store.is_cold()
                        && let Some(id) = open.keep_ref(source.id, &item, TOKENIZER_VERSION)?
                    {
                        let names: Vec<String> =
                            item.attachments.iter().map(|a| a.name.clone()).collect();
                        let title = index_tokens(item.title.as_deref().unwrap_or(""));
                        let body = body_tokens(&item.text, &names);
                        open.write_fts(id, Some((&title, &body)), TOKENIZER_VERSION)?;
                    }
                    pending += 1;
                    received += 1;
                    (job.progress)(Progress::Ingest {
                        source: name.to_string(),
                        items: received,
                    });
                }
            }
            Record::Delete { id } => {
                open.delete_item(source.id, &id, clock.now_ms())?;
            }
            Record::Cursor { value } => {
                open.set_cursor(source.id, &value.to_string())?;
                tx.take().expect("checked above").commit()?;
                report.items += pending;
                pending = 0;
                tx = Some(store.begin()?);
            }
            Record::Log { level, .. } if level == "warn" => report.warnings += 1,
            // The other levels are for the log file only; the plugin runner consumes `done`.
            Record::Log { .. } | Record::Done => {}
        }
        Ok(())
    })?;
    tx.take()
        .expect("a transaction is open after the last record")
        .commit()?;
    report.items += pending;
    if store.is_cold() {
        return Ok(());
    }

    // After the fetch, so that rules that fail on a stored item do not keep new items out.
    if options.reannotate && !describe.capabilities.annotate {
        return Err(invalid(
            "the plugin does not answer annotate, so it cannot give stored items their category again"
                .to_string(),
        ));
    }
    let replay = options.reannotate || (!new && describe.annotator != source.annotator);
    if describe.capabilities.annotate && replay {
        annotate(store, source.id, plugin, job)?;
    }
    if describe.annotator != source.annotator {
        let tx = store.begin()?;
        tx.set_annotator(source.id, describe.annotator.as_deref())?;
        tx.commit()?;
    }
    Ok(())
}

/// Has the plugin state the category of every stored item of the source, and stores what changed.
/// A page of items is committed as a whole.
fn annotate(store: &Store, source_id: i64, plugin: &dyn Plugin, job: &Job<'_>) -> Result<()> {
    let mut after = 0;
    loop {
        job.check()?;
        // No transaction stays open while the plugin runs.
        let page = store
            .begin()?
            .stored_items(source_id, after, ANNOTATE_PAGE_BYTES)?;
        let Some((last, _)) = page.last() else {
            return Ok(());
        };
        after = *last;
        let items: Vec<Item> = page.into_iter().map(|(_, item)| item).collect();
        let answers = plugin.annotate(&items)?;
        if answers.len() != items.len() {
            return Err(Error::Plugin(PluginError::Annotate(format!(
                "the plugin answered {} of {} items",
                answers.len(),
                items.len()
            ))));
        }
        let tx = store.begin()?;
        for (item, answer) in items.iter().zip(&answers) {
            check_category(&item.id, answer.category.as_deref())?;
            check_aliases(&item.id, &answer.aliases)?;
            tx.set_category(source_id, &item.id, answer.category.as_deref())?;
            tx.add_aliases(source_id, &item.id, &answer.aliases)?;
        }
        tx.commit()?;
    }
}

fn check_aliases(id: &str, aliases: &[String]) -> Result<()> {
    if aliases.iter().any(String::is_empty) {
        return Err(invalid(format!(
            "item {id:?}: an alias of its container is empty"
        )));
    }
    Ok(())
}

fn check_category(id: &str, category: Option<&str>) -> Result<()> {
    match category {
        Some(category) if msgarc_protocol::category_parts(category).is_none() => {
            Err(invalid(format!(
                "item {id:?}: {category:?} is not a category (noise/NAME or auto/NAME, the name at most 32 lowercase letters, digits, - and _)"
            )))
        }
        _ => Ok(()),
    }
}

/// The stored items of one `annotate` call, as the bytes of their records. A call holds at least
/// one item.
const ANNOTATE_PAGE_BYTES: usize = 4 * 1024 * 1024;

/// The longest `ref` of an item and of an attachment (`PROTOCOL.md`).
const MAX_REF_CHARS: usize = 2_000;

fn check_describe(describe: &Describe) -> Result<()> {
    if describe.name.is_empty() || describe.kind.is_empty() {
        return Err(Error::Plugin(PluginError::Describe(
            "name and kind must not be empty".to_string(),
        )));
    }
    match describe
        .restrictions
        .iter()
        .find(|restriction| !is_restriction_name(restriction))
    {
        Some(restriction) => Err(Error::Plugin(PluginError::Describe(format!(
            "{restriction:?} is not a restriction name (at most 32 lowercase letters, digits, - and _)"
        )))),
        None => Ok(()),
    }
}

/// Checks an item record and converts it to what the store takes. Error texts name the item, not its content.
fn new_item(tx: &Tx<'_>, item: Item) -> Result<NewItem> {
    if item.id.is_empty() {
        return Err(invalid("an item has an empty id".to_string()));
    }
    if item.container.id.is_empty() {
        return Err(invalid(format!(
            "item {:?}: container.id is empty",
            item.id
        )));
    }
    let time = |field: &str, text: &str| -> Result<i64> {
        let ts: jiff::Timestamp = text.parse().map_err(|_| {
            invalid(format!(
                "item {:?}: {field} is not an RFC 3339 time with an offset",
                item.id
            ))
        })?;
        Ok(ts.as_millisecond())
    };
    let ts_ms = time("ts", &item.ts)?;
    let edited_ms = item
        .edited_ts
        .as_deref()
        .map(|text| time("edited_ts", text))
        .transpose()?;
    let mut reactions = None;
    if let Some(stated) = item.reactions {
        let mut kept = Vec::with_capacity(stated.len());
        for reaction in stated {
            let chars = reaction.key.chars().count();
            if chars == 0 || chars > msgarc_protocol::MAX_REACTION_KEY_CHARS {
                return Err(invalid(format!(
                    "item {:?}: the key of a reaction has 1 to {} characters",
                    item.id,
                    msgarc_protocol::MAX_REACTION_KEY_CHARS
                )));
            }
            if reaction.sender.id.is_none() && reaction.sender.name.is_none() {
                return Err(invalid(format!(
                    "item {:?}: a reaction needs a sender id or a sender name",
                    item.id
                )));
            }
            let ts_ms = match &reaction.ts {
                Some(text) => Some(time("the ts of a reaction", text)?),
                None => None,
            };
            kept.push(NewReaction {
                key: reaction.key,
                sender_id: reaction.sender.id,
                sender_name: reaction.sender.name,
                ts_ms,
            });
        }
        reactions = Some(kept);
    }
    // The queries sort an item without `seq` as this value; a real one would tie with it.
    if item.seq == Some(i64::MIN) {
        return Err(invalid(format!(
            "item {:?}: seq must be greater than {}",
            item.id,
            i64::MIN
        )));
    }
    if let Some(restriction) = item
        .restrictions
        .iter()
        .find(|restriction| !is_restriction_name(restriction))
    {
        return Err(invalid(format!(
            "item {:?}: {restriction:?} is not a restriction name (at most 32 lowercase letters, digits, - and _)",
            item.id
        )));
    }
    check_category(&item.id, item.category.as_deref())?;
    check_aliases(&item.id, &item.container.aliases)?;
    if item
        .recipients
        .iter()
        .any(|recipient| recipient.name.is_none() && recipient.address.is_none())
    {
        return Err(invalid(format!(
            "item {:?}: a recipient needs a name or an address",
            item.id
        )));
    }
    if item
        .reference
        .as_deref()
        .is_some_and(|reference| reference.is_empty() || reference.chars().count() > MAX_REF_CHARS)
    {
        return Err(invalid(format!(
            "item {:?}: the ref has 1 to {MAX_REF_CHARS} characters",
            item.id
        )));
    }
    // SQLite integers are signed.
    if item
        .attachments
        .iter()
        .any(|attachment| attachment.size.is_some_and(|size| size > i64::MAX as u64))
    {
        return Err(invalid(format!(
            "item {:?}: the size of an attachment is at most {}",
            item.id,
            i64::MAX
        )));
    }
    let mut attachments = item.attachments;
    for attachment in &mut attachments {
        let Some(stored) = attachment.stored else {
            // Without an original there is nothing to read back or to compare.
            attachment.reference = None;
            attachment.hash = None;
            continue;
        };
        if !attachment.reference.as_deref().is_some_and(|reference| {
            !reference.is_empty() && reference.chars().count() <= MAX_REF_CHARS
        }) {
            return Err(invalid(format!(
                "item {:?}: a stored attachment needs a ref of 1 to {MAX_REF_CHARS} characters",
                item.id
            )));
        }
        let hash_needed = stored == msgarc_protocol::Stored::Owned;
        if attachment.hash.is_none() && hash_needed
            || attachment
                .hash
                .as_deref()
                .is_some_and(|hash| !msgarc_protocol::is_hash(hash))
        {
            return Err(invalid(format!(
                "item {:?}: the hash of an attachment is 64 lowercase hex digits, and an owned one needs it",
                item.id
            )));
        }
    }
    Ok(NewItem {
        reference: item.reference,
        restriction_mask: tx.restriction_mask(&item.restrictions)?,
        category: item.category,
        edited_ms,
        reactions,
        attachments,
        extra: item.extra.as_ref().map(|extra| extra.to_string()),
        recipients: item.recipients,
        folder: item.folder,
        src_item_id: item.id,
        container_id: item.container.id,
        container_aliases: item.container.aliases,
        container_name: item.container.name,
        sender_id: item.sender.id,
        sender_name: item.sender.name,
        ts_ms,
        seq: item.seq,
        title: item.title,
        text: item.text,
        reply_to: item.reply_to,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use super::*;
    use crate::Error;
    use crate::pipeline::Job;
    use crate::plugin::{Annotated, Describe, PluginError, Record, Value};

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    type Rule = Box<dyn Fn(&crate::plugin::Item) -> Option<String>>;
    type Aliases = Box<dyn Fn(&crate::plugin::Item) -> Vec<String>>;

    /// A plugin that replays records. `fail` makes it end like a process that exits with code 3.
    struct Fake {
        describe: Describe,
        records: Vec<Value>,
        fail: bool,
        cursors_seen: RefCell<Vec<Option<Value>>>,
        /// The category of a stored item, as `annotate` answers it.
        rule: Option<Rule>,
        /// The aliases `annotate` answers for a stored item.
        aliases: Option<Aliases>,
        /// The ids of the items of each `annotate` call.
        annotated: RefCell<Vec<Vec<String>>>,
        /// The `annotate` call, counted from 0, that fails.
        annotate_fails_at: Option<usize>,
        /// `annotate` answers one item less than it was given.
        answers_short: bool,
    }

    impl Fake {
        fn new(records: Vec<Value>) -> Fake {
            Fake {
                describe: serde_json::from_value(
                    json!({"protocol": 2, "name": "fake", "kind": "chat"}),
                )
                .unwrap(),
                records,
                fail: false,
                cursors_seen: RefCell::new(Vec::new()),
                rule: None,
                aliases: None,
                annotated: RefCell::new(Vec::new()),
                annotate_fails_at: None,
                answers_short: false,
            }
        }

        /// A plugin that answers `annotate` by `rule` and names its rules `annotator`.
        fn annotating(
            mut self,
            annotator: Option<&str>,
            rule: impl Fn(&crate::plugin::Item) -> Option<String> + 'static,
        ) -> Fake {
            self.describe.capabilities.annotate = true;
            self.describe.annotator = annotator.map(str::to_string);
            self.rule = Some(Box::new(rule));
            self
        }

        fn failing(records: Vec<Value>) -> Fake {
            Fake {
                fail: true,
                ..Fake::new(records)
            }
        }

        fn restrictions(mut self, restrictions: &[&str]) -> Fake {
            self.describe.restrictions = restrictions.iter().map(|l| l.to_string()).collect();
            self
        }
    }

    impl Plugin for Fake {
        fn describe(&self) -> Result<Describe> {
            Ok(self.describe.clone())
        }

        fn fetch(
            &self,
            cursor: Option<&Value>,
            sink: &mut dyn FnMut(Record) -> Result<()>,
        ) -> Result<()> {
            self.cursors_seen.borrow_mut().push(cursor.cloned());
            for record in &self.records {
                sink(
                    serde_json::from_value(record.clone()).expect("test records are well-formed"),
                )?;
            }
            if self.fail {
                Err(Error::Plugin(PluginError::Exit(Some(3))))
            } else {
                Ok(())
            }
        }

        fn attachment(
            &self,
            _reference: &str,
            _sink: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<Option<(crate::plugin::Missing, String)>> {
            unreachable!("ingest asks for no original")
        }

        fn discard(&self, _hashes: &[String]) -> Result<u64> {
            unreachable!("ingest discards through the queue")
        }

        fn annotate(&self, items: &[crate::plugin::Item]) -> Result<Vec<Annotated>> {
            let call = self.annotated.borrow().len();
            self.annotated
                .borrow_mut()
                .push(items.iter().map(|item| item.id.clone()).collect());
            if self.annotate_fails_at == Some(call) {
                return Err(Error::Plugin(PluginError::Exit(Some(3))));
            }
            let rule = self.rule.as_ref().expect("the test gave a rule");
            let mut answers: Vec<_> = items
                .iter()
                .map(|item| Annotated {
                    category: rule(item),
                    aliases: self
                        .aliases
                        .as_ref()
                        .map_or_else(Vec::new, |rule| rule(item)),
                })
                .collect();
            if self.answers_short {
                answers.pop();
            }
            Ok(answers)
        }
    }

    fn ingest_with(store: &Store, plugin: &Fake, options: IngestOptions) -> IngestReport {
        ingest_source(
            store,
            &FixedClock(1_000),
            "chat-main",
            plugin,
            options,
            &Job::cli(),
        )
        .unwrap()
    }

    /// The category of every stored item, by its id.
    fn categories(store: &Store) -> Vec<(String, Option<String>)> {
        let mut statement = store
            .conn()
            .prepare("SELECT src_item_id, category || '/' || category_name FROM items ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn with_category(id: &str, text: &str, category: &str) -> Value {
        let mut record = item(id, text);
        record["category"] = json!(category);
        record
    }

    fn by_id(pairs: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
        pairs
            .iter()
            .map(|(id, category)| (id.to_string(), category.map(str::to_string)))
            .collect()
    }

    fn annotator_of(store: &Store) -> Option<String> {
        store.source("chat-main").unwrap().unwrap().annotator
    }

    #[test]
    fn an_item_keeps_the_category_its_record_states() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::new(vec![
            item("1", "점심 뭐 먹지"),
            with_category("2", "patch set 2", "auto/gerrit"),
            with_category("3", "당첨되셨습니다", "noise/spam"),
        ]);
        assert_eq!(ingest(&store, &plugin).error, None);
        assert_eq!(
            categories(&store),
            by_id(&[
                ("1", None),
                ("2", Some("auto/gerrit")),
                ("3", Some("noise/spam"))
            ])
        );
        // The record states the category anew every time: none replaces one.
        let again = Fake::new(vec![
            with_category("1", "점심 뭐 먹지", "auto/bot"),
            item("2", "patch set 2"),
        ]);
        assert_eq!(ingest(&store, &again).error, None);
        assert_eq!(
            categories(&store),
            by_id(&[
                ("1", Some("auto/bot")),
                ("2", None),
                ("3", Some("noise/spam"))
            ])
        );
    }

    #[test]
    fn a_category_the_host_cannot_accept_fails_the_run() {
        for category in [
            "junk/spam",
            "noise",
            "noise/",
            "/spam",
            "noise/Spam",
            "noise/a/b",
            "noise/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "",
        ] {
            let store = Store::open_in_memory().unwrap();
            let plugin = Fake::new(vec![
                item("1", "kept by the cursor"),
                cursor(1),
                with_category("2", "refused", category),
            ]);
            let report = ingest(&store, &plugin);
            let error = report.error.expect(category);
            assert!(error.contains("item \"2\""), "{category}: {error}");
            assert!(error.contains("category"), "{category}: {error}");
            assert!(!error.contains("refused"), "no item text in an error");
            assert_eq!(texts(&store), ["kept by the cursor"], "{category}");
        }
        // The longest name.
        let store = Store::open_in_memory().unwrap();
        let longest = format!("auto/{}", "a".repeat(32));
        let plugin = Fake::new(vec![with_category("1", "t", &longest)]);
        assert_eq!(ingest(&store, &plugin).error, None);
    }

    fn review_rule(item: &crate::plugin::Item) -> Option<String> {
        item.text
            .contains("patch set")
            .then(|| "auto/gerrit".to_string())
    }

    #[test]
    fn another_annotator_gives_the_stored_items_their_category_again() {
        let store = Store::open_in_memory().unwrap();
        // The first run of a source: its items carry the categories of these rules already.
        let first = Fake::new(vec![
            item("1", "점심 뭐 먹지"),
            item("2", "patch set 2 uploaded"),
            with_category("3", "빌드 실패", "noise/ci"),
            cursor(3),
        ])
        .annotating(Some("rules-1"), |_| {
            unreachable!("a new source is not replayed")
        });
        assert_eq!(ingest(&store, &first).error, None);
        assert_eq!(annotator_of(&store).as_deref(), Some("rules-1"));
        assert!(first.annotated.borrow().is_empty());
        store
            .conn()
            .execute("UPDATE containers SET dirty_from_ms = NULL", [])
            .unwrap();

        // The rules changed: every stored item is asked about, and the answer replaces what it had.
        let second =
            Fake::new(vec![item("4", "새 메시지")]).annotating(Some("rules-2"), review_rule);
        assert_eq!(ingest(&store, &second).error, None);
        assert_eq!(*second.annotated.borrow(), [["1", "2", "3", "4"]]);
        assert_eq!(
            categories(&store),
            by_id(&[
                ("1", None),
                ("2", Some("auto/gerrit")),
                ("3", None),
                ("4", None)
            ])
        );
        assert_eq!(annotator_of(&store).as_deref(), Some("rules-2"));
        assert!(
            count(&store, "SELECT dirty_from_ms IS NOT NULL FROM containers") == 1,
            "a changed category chunks the container again"
        );

        // The same rules again: nothing is asked.
        let third = Fake::new(vec![]).annotating(Some("rules-2"), |_| unreachable!("same rules"));
        assert_eq!(ingest(&store, &third).error, None);
        assert!(third.annotated.borrow().is_empty());
    }

    fn mail(id: &str, container: &str, aliases: &[&str]) -> Value {
        json!({"type": "item", "id": id, "container": {"id": container, "aliases": aliases},
               "sender": {"name": "Kim"}, "ts": "2026-11-27T19:35:00+09:00", "text": id})
    }

    /// The ids of the items of each container, in the order the containers were stored.
    fn threads(store: &Store) -> Vec<String> {
        let mut select = store
            .conn()
            .prepare(
                "SELECT (SELECT group_concat(src_item_id, ' ')
                         FROM (SELECT src_item_id FROM items WHERE container_id = c.id ORDER BY src_item_id))
                 FROM containers c ORDER BY c.id",
            )
            .unwrap();
        select
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn the_aliases_of_a_record_merge_the_containers_they_name() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::new(vec![
            mail("a", "a", &[]),
            mail("c", "b", &["c"]),
            cursor(1),
            mail("b", "a", &["b"]),
        ]);
        assert_eq!(ingest(&store, &plugin).error, None);
        assert_eq!(threads(&store), ["a b c"]);
    }

    #[test]
    fn annotate_adds_the_aliases_it_answers_to_the_containers_of_stored_items() {
        let store = Store::open_in_memory().unwrap();
        let stored = vec![
            mail("a", "a", &[]),
            mail("b", "b", &[]),
            mail("c", "c", &[]),
        ];
        let first = Fake::new(stored).annotating(Some("rules-1"), |_| None);
        assert_eq!(ingest(&store, &first).error, None);
        assert_eq!(threads(&store), ["a", "b", "c"]);

        let mut second = Fake::new(vec![]).annotating(Some("rules-2"), |_| None);
        second.aliases = Some(Box::new(|item| match item.id.as_str() {
            "c" => vec!["a".to_string()],
            _ => Vec::new(),
        }));
        assert_eq!(ingest(&store, &second).error, None);
        assert_eq!(threads(&store), ["a c", "b"]);

        // An alias the host cannot accept fails the run.
        let mut third = Fake::new(vec![]).annotating(Some("rules-3"), |_| None);
        third.aliases = Some(Box::new(|_| vec![String::new()]));
        let report = ingest(&store, &third);
        assert!(
            report.error.as_ref().is_some_and(|e| e.contains("alias")),
            "{report:?}"
        );
        assert_eq!(annotator_of(&store).as_deref(), Some("rules-2"));
    }

    #[test]
    fn the_replay_hands_the_plugin_the_record_it_wrote() {
        let store = Store::open_in_memory().unwrap();
        let record = json!({"type": "item", "id": "m1", "container": {"id": "t1", "name": "주간 보고"},
            "sender": {"id": "kim@example.com", "name": "Kim"}, "ts": "2026-11-27T19:35:00+09:00",
            "text": "본문", "title": "주간 보고", "folder": "INBOX", "restrictions": ["corp"],
            "recipients": [{"role": "to", "name": "Lee"}],
            "extra": {"headers": "X-Gerrit-MessageType: newpatchset"}, "category": "noise/bulk"});
        assert_eq!(ingest(&store, &Fake::new(vec![record.clone()])).error, None);

        let seen = std::rc::Rc::new(RefCell::new(Vec::new()));
        let keep = seen.clone();
        let plugin = Fake::new(vec![]).annotating(Some("rules-1"), move |item| {
            keep.borrow_mut().push(serde_json::to_value(item).unwrap());
            item.category.clone()
        });
        assert_eq!(ingest(&store, &plugin).error, None);
        let mut expected = record;
        expected.as_object_mut().unwrap().remove("type");
        expected["ts"] = json!("2026-11-27T10:35:00Z");
        assert_eq!(*seen.borrow(), [expected]);
        assert_eq!(categories(&store), by_id(&[("m1", Some("noise/bulk"))]));
    }

    #[test]
    fn reannotate_asks_whatever_the_annotator_says() {
        let store = Store::open_in_memory().unwrap();
        let rules = || Fake::new(vec![item("1", "patch set 1")]).annotating(None, review_rule);
        assert_eq!(ingest(&store, &rules()).error, None);
        let plain = rules();
        assert_eq!(ingest(&store, &plain).error, None);
        assert!(
            plain.annotated.borrow().is_empty(),
            "no annotator, no change"
        );
        store
            .conn()
            .execute("UPDATE items SET category = NULL, category_name = NULL", [])
            .unwrap();

        let asked = Fake::new(vec![]).annotating(None, review_rule);
        let options = IngestOptions {
            reannotate: true,
            ..Default::default()
        };
        assert_eq!(ingest_with(&store, &asked, options).error, None);
        assert_eq!(*asked.annotated.borrow(), [["1"]]);
        assert_eq!(categories(&store), by_id(&[("1", Some("auto/gerrit"))]));

        // A plugin that cannot do it says so instead of doing nothing.
        let error = ingest_with(&store, &Fake::new(vec![]), options)
            .error
            .unwrap();
        assert!(error.contains("annotate"), "{error}");
    }

    #[test]
    fn a_replay_that_fails_starts_again_with_the_next_run() {
        let store = Store::open_in_memory().unwrap();
        // Two items that do not fit one page.
        let big = "patch set ".repeat(ANNOTATE_PAGE_BYTES / 10 / 2 + 1);
        let first = Fake::new(vec![item("1", &big), item("2", &big), cursor(2)]);
        assert_eq!(ingest(&store, &first).error, None);

        let mut failing = Fake::new(vec![item("3", "arrives all the same"), cursor(3)])
            .annotating(Some("rules-1"), review_rule);
        failing.annotate_fails_at = Some(1);
        let report = ingest(&store, &failing);
        assert!(report.error.is_some());
        assert_eq!(report.items, 1, "what was fetched stays");
        assert_eq!(*failing.annotated.borrow(), [vec!["1"], vec!["2", "3"]]);
        assert_eq!(annotator_of(&store), None, "the replay is not done");
        assert_eq!(
            categories(&store),
            by_id(&[("1", Some("auto/gerrit")), ("2", None), ("3", None)]),
            "a finished page is kept"
        );

        let whole = Fake::new(vec![]).annotating(Some("rules-1"), review_rule);
        assert_eq!(ingest(&store, &whole).error, None);
        assert_eq!(
            *whole.annotated.borrow(),
            [vec!["1"], vec!["2", "3"]],
            "from the first item again"
        );
        assert_eq!(annotator_of(&store).as_deref(), Some("rules-1"));
        assert_eq!(
            categories(&store),
            by_id(&[
                ("1", Some("auto/gerrit")),
                ("2", Some("auto/gerrit")),
                ("3", None)
            ])
        );
    }

    #[test]
    fn an_annotate_answer_the_host_cannot_accept_fails_the_run_and_changes_nothing() {
        let store = Store::open_in_memory().unwrap();
        let first = Fake::new(vec![
            with_category("1", "a", "noise/spam"),
            with_category("2", "b", "noise/spam"),
        ]);
        assert_eq!(ingest(&store, &first).error, None);
        let unchanged = by_id(&[("1", Some("noise/spam")), ("2", Some("noise/spam"))]);

        let unknown = Fake::new(vec![]).annotating(Some("rules-1"), |item| {
            Some(if item.id == "1" { "auto/bot" } else { "junk/x" }.to_string())
        });
        let error = ingest(&store, &unknown).error.unwrap();
        assert!(error.contains("item \"2\""), "{error}");
        assert_eq!(categories(&store), unchanged, "a page is all or nothing");
        assert_eq!(annotator_of(&store), None);

        let mut short = Fake::new(vec![]).annotating(Some("rules-1"), |_| None);
        short.answers_short = true;
        let error = ingest(&store, &short).error.unwrap();
        assert!(error.contains("1 of 2"), "{error}");
        assert_eq!(categories(&store), unchanged);
    }

    fn item(id: &str, text: &str) -> Value {
        json!({"type": "item", "id": id, "container": {"id": "r1", "name": "가족방"},
               "sender": {"id": "u1", "name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": text})
    }

    fn cursor(value: i64) -> Value {
        json!({"type": "cursor", "value": {"line": value}})
    }

    fn ingest(store: &Store, plugin: &Fake) -> IngestReport {
        ingest_source(
            store,
            &FixedClock(1_000),
            "chat-main",
            plugin,
            IngestOptions::default(),
            &Job::cli(),
        )
        .unwrap()
    }

    fn count(store: &Store, sql: &str) -> i64 {
        store.conn().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn texts(store: &Store) -> Vec<String> {
        let mut statement = store
            .conn()
            .prepare("SELECT text FROM items WHERE deleted_at IS NULL ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn last_job(store: &Store) -> (String, Option<i64>, Option<i64>, Option<String>) {
        store
            .conn()
            .query_row(
                "SELECT status, source_id, items_in, error FROM job_runs ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn r1_new_items_are_added_and_r2_known_items_are_not_stored_twice() {
        let store = Store::open_in_memory().unwrap();
        let first = Fake::new(vec![
            item("1", "하나"),
            item("2", "둘"),
            item("3", "셋"),
            cursor(3),
        ]);
        assert_eq!(
            ingest(&store, &first),
            IngestReport {
                items: 3,
                warnings: 0,
                error: None
            }
        );
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 3);

        let second = Fake::new(vec![item("4", "넷"), item("5", "다섯"), cursor(5)]);
        ingest(&store, &second);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            5,
            "exactly the two new items are added"
        );
        assert_eq!(
            second.cursors_seen.borrow()[0],
            Some(json!({"line": 3})),
            "the stored cursor is handed back"
        );

        let everything = Fake::new(vec![
            item("1", "하나"),
            item("2", "둘"),
            item("3", "셋"),
            item("4", "넷"),
            item("5", "다섯"),
        ]);
        ingest(&store, &everything);
        ingest(&store, &everything);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            5,
            "re-ingesting the same input changes nothing"
        );
        assert_eq!(texts(&store), ["하나", "둘", "셋", "넷", "다섯"]);
    }

    #[test]
    fn r3_kind_container_sender_time_and_body_are_preserved() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("r1:8812", "주간회의 자료 공유합니다")]),
        );
        let row: (String, String, String, String, i64, String) = store
            .conn()
            .query_row(
                "SELECT s.kind, c.src_container_id, c.name, i.sender_name, i.ts_ms, i.text
                 FROM items i JOIN sources s ON s.id = i.source_id JOIN containers c ON c.id = i.container_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "chat".into(),
                "r1".into(),
                "가족방".into(),
                "홍길동".into(),
                1_795_775_700_000,
                "주간회의 자료 공유합니다".into()
            )
        );
        assert_eq!(count(&store, "SELECT ingested_at FROM items"), 1_000);
    }

    #[test]
    fn an_attachment_with_an_original_needs_its_ref_and_hash() {
        let hash = "0f".repeat(32);
        let with = |attachment: Value| {
            let mut mail = item("m1", "본문");
            mail["attachments"] = json!([attachment]);
            mail
        };
        for (attachment, problem) in [
            (json!({"name": "a", "stored": "owned", "hash": hash}), "ref"),
            (
                json!({"name": "a", "stored": "referenced", "ref": ""}),
                "ref",
            ),
            (
                json!({"name": "a", "stored": "referenced", "ref": "x".repeat(2001)}),
                "ref",
            ),
            (json!({"name": "a", "stored": "owned", "ref": "r"}), "hash"),
            (
                json!({"name": "a", "stored": "owned", "ref": "r", "hash": "0F".repeat(32)}),
                "hash",
            ),
            (
                json!({"name": "a", "stored": "referenced", "ref": "r", "hash": "abc"}),
                "hash",
            ),
        ] {
            let store = Store::open_in_memory().unwrap();
            let report = ingest(&store, &Fake::new(vec![with(attachment.clone())]));
            let error = report.error.unwrap_or_default();
            assert!(
                error.contains("\"m1\"") && error.contains(problem),
                "{attachment}: {error}"
            );
            assert_eq!(count(&store, "SELECT count(*) FROM items"), 0);
        }

        let store = Store::open_in_memory().unwrap();
        let report = ingest(
            &store,
            &Fake::new(vec![with(
                json!({"name": "a", "stored": "referenced", "ref": "r", "hash": hash}),
            )]),
        );
        assert_eq!(report.error, None);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM item_attachments WHERE stored = 'referenced' AND ref = 'r' AND hash IS NOT NULL"
            ),
            1
        );
    }

    #[test]
    fn an_attachment_without_an_original_keeps_no_ref() {
        let store = Store::open_in_memory().unwrap();
        let mut mail = item("m1", "본문");
        mail["attachments"] = json!([{"name": "a", "ref": "r", "hash": "not a hash"}]);
        assert_eq!(ingest(&store, &Fake::new(vec![mail])).error, None);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM item_attachments WHERE stored IS NULL AND ref IS NULL AND hash IS NULL"
            ),
            1
        );
    }

    #[test]
    fn an_attachment_size_beyond_what_the_archive_holds_fails_the_ingest() {
        let with = |size: u64| {
            let mut mail = item("m1", "본문");
            mail["attachments"] = json!([{"name": "a", "size": size}]);
            mail
        };
        let store = Store::open_in_memory().unwrap();
        let report = ingest(&store, &Fake::new(vec![with(i64::MAX as u64 + 1)]));
        let error = report.error.unwrap_or_default();
        assert!(
            error.contains("\"m1\"") && error.contains("size"),
            "{error}"
        );
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 0);

        let store = Store::open_in_memory().unwrap();
        let report = ingest(&store, &Fake::new(vec![with(i64::MAX as u64)]));
        assert_eq!(report.error, None);
        assert_eq!(count(&store, "SELECT size FROM item_attachments"), i64::MAX);
    }

    #[test]
    fn optional_item_fields_are_stored() {
        let store = Store::open_in_memory().unwrap();
        let mail = json!({"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "kim"},
            "ts": "2026-01-02T03:04:05.678Z", "seq": 7, "title": "주간 보고", "text": "본문", "reply_to": "m0",
            "attachments": [{"name": "a.pdf", "mime": "application/pdf", "size": 10}], "extra": {"to": ["lee"]},
            "recipients": [{"role": "to", "name": "Lee", "address": "lee@example.com"}], "folder": "INBOX"});
        ingest(&store, &Fake::new(vec![mail]));
        let row: (i64, i64, String, String, String, String, Option<String>) = store
            .conn()
            .query_row(
                "SELECT ts_ms, seq, title, reply_to,
                        (SELECT json_group_array(json_object('name', name, 'mime', mime, 'size', size)) FROM item_attachments),
                        extra, (SELECT name FROM containers) FROM items",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        assert_eq!(row.0, 1_767_323_045_678);
        assert_eq!(
            (row.1, row.2.as_str(), row.3.as_str()),
            (7, "주간 보고", "m0")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&row.4).unwrap(),
            json!([{"name": "a.pdf", "mime": "application/pdf", "size": 10}])
        );
        assert_eq!(
            serde_json::from_str::<Value>(&row.5).unwrap(),
            json!({"to": ["lee"]})
        );
        assert_eq!(row.6, None);
        let (folder, recipient): (String, String) = store
            .conn()
            .query_row(
                "SELECT folder, (SELECT role || ' ' || name || ' ' || address FROM item_recipients) FROM items",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (folder.as_str(), recipient.as_str()),
            ("INBOX", "to Lee lee@example.com")
        );
    }

    #[test]
    fn r22_a_failure_discards_only_what_came_after_the_last_cursor() {
        let store = Store::open_in_memory().unwrap();
        let broken = Fake::failing(vec![item("1", "하나"), cursor(1), item("2", "둘")]);
        let report = ingest(&store, &broken);
        assert_eq!(report.items, 1);
        assert!(
            report.error.as_deref().unwrap().contains("code 3"),
            "{report:?}"
        );
        assert_eq!(texts(&store), ["하나"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
        let (status, source, items_in, error) = last_job(&store);
        assert_eq!(
            (status.as_str(), source, items_in),
            ("failed", Some(1), Some(1))
        );
        assert!(error.unwrap().contains("code 3"));

        let resumed = Fake::new(vec![item("2", "둘"), cursor(2)]);
        assert_eq!(
            ingest(&store, &resumed),
            IngestReport {
                items: 1,
                warnings: 0,
                error: None
            }
        );
        assert_eq!(resumed.cursors_seen.borrow()[0], Some(json!({"line": 1})));
        assert_eq!(texts(&store), ["하나", "둘"]);
        assert_eq!(last_job(&store).0, "ok");
    }

    #[test]
    fn r22_a_failure_without_a_cursor_leaves_count_and_content_unchanged() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "원래")]));
        let broken = Fake::failing(vec![
            item("1", "바뀜"),
            item("2", "새것"),
            json!({"type": "delete", "id": "1"}),
        ]);
        let report = ingest(&store, &broken);
        assert_eq!(report.items, 0);
        assert!(report.error.is_some());
        assert_eq!(texts(&store), ["원래"]);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 1);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM job_runs WHERE status = 'failed'"
            ),
            1
        );
    }

    #[test]
    fn items_after_the_last_cursor_are_committed_at_the_end_without_moving_the_cursor() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), cursor(1), item("2", "꼬리")]),
        );
        assert_eq!(texts(&store), ["하나", "꼬리"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
        ingest(&store, &Fake::new(vec![item("2", "꼬리"), cursor(2)]));
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            2,
            "the tail arrives again and is not duplicated"
        );
    }

    #[test]
    fn a_full_run_sends_no_cursor_and_its_first_cursor_replaces_the_stored_one() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), item("2", "둘"), cursor(2)]),
        );
        let again = Fake::new(vec![
            item("1", "하나"),
            cursor(1),
            item("2", "둘 수정"),
            cursor(2),
        ]);
        let full = IngestOptions {
            full: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(2_000),
            "chat-main",
            &again,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(again.cursors_seen.borrow()[0], None);
        assert_eq!(
            texts(&store),
            ["하나", "둘 수정"],
            "known items are skipped, changed ones updated"
        );
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 2);

        let interrupted = Fake::failing(vec![item("1", "하나"), cursor(1), item("2", "둘 수정")]);
        ingest_source(
            &store,
            &FixedClock(3_000),
            "chat-main",
            &interrupted,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
    }

    #[test]
    fn a_delete_record_hides_the_item_and_a_later_item_record_brings_it_back() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), item("2", "둘")]));
        ingest(
            &store,
            &Fake::new(vec![
                json!({"type": "delete", "id": "1"}),
                json!({"type": "delete", "id": "none"}),
            ]),
        );
        assert_eq!(texts(&store), ["둘"]);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            2,
            "the row is kept as a tombstone"
        );
        assert_eq!(
            count(
                &store,
                "SELECT deleted_at FROM items WHERE src_item_id = '1'"
            ),
            1_000
        );
        ingest(&store, &Fake::new(vec![item("1", "하나")]));
        assert_eq!(texts(&store), ["하나", "둘"]);
    }

    #[test]
    fn records_the_host_cannot_accept_fail_the_run() {
        let bad_records = [
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "yesterday", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00", "text": ""}),
            json!({"type": "item", "id": "", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": ""}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": "r", "aliases": ["t", ""]}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "restrictions": ["Not Valid"]}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "seq": i64::MIN}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "recipients": [{"role": "to"}]}),
        ];
        for bad in bad_records {
            let store = Store::open_in_memory().unwrap();
            let report = ingest(
                &store,
                &Fake::new(vec![
                    item("1", "하나"),
                    cursor(1),
                    item("2", "둘"),
                    bad.clone(),
                ]),
            );
            assert!(report.error.is_some(), "{bad}");
            if bad["recipients"][0]["role"] == "to" {
                assert!(
                    report
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("a recipient needs a name or an address"),
                    "{:?}",
                    report.error
                );
            }
            assert_eq!(texts(&store), ["하나"], "{bad}");
            assert_eq!(last_job(&store).0, "failed");
        }
    }

    /// `(key, who, sender_id, sender_name, ts_ms, observed_ms)`.
    type ReactionRow = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        i64,
    );

    /// Every reaction, in key order.
    fn reactions(store: &Store) -> Vec<ReactionRow> {
        let mut statement = store
            .conn()
            .prepare(
                "SELECT key, who, sender_id, sender_name, ts_ms, observed_ms FROM item_reactions ORDER BY key, who",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn r52_reactions_and_the_edit_time_of_a_record_are_stored() {
        let store = Store::open_in_memory().unwrap();
        let mut record = item("1", "내일 10시 괜찮을까요?");
        record["edited_ts"] = json!("2026-11-27T19:40:00+09:00");
        record["reactions"] = json!([
            {"key": "ok", "sender": {"id": "u7", "name": "김서연"}, "ts": "2026-11-27T19:36:00+09:00"},
            {"key": "like", "sender": {"name": "이도윤"}},
        ]);
        assert_eq!(ingest(&store, &Fake::new(vec![record])).error, None);

        assert_eq!(
            count(&store, "SELECT edited_ms FROM items"),
            1_795_776_000_000
        );
        assert_eq!(
            reactions(&store),
            [
                (
                    "like".into(),
                    "n이도윤".into(),
                    None,
                    Some("이도윤".into()),
                    None,
                    1_000
                ),
                (
                    "ok".into(),
                    "iu7".into(),
                    Some("u7".into()),
                    Some("김서연".into()),
                    Some(1_795_775_760_000),
                    1_000
                ),
            ]
        );
    }

    #[test]
    fn r52_reactions_or_an_edit_time_the_host_cannot_accept_fail_the_run() {
        let with = |field: &str, value: Value| {
            let mut record = item("2", "둘");
            record[field] = value;
            record
        };
        let bad_records = [
            with("reactions", json!([{"key": "", "sender": {"name": "n"}}])),
            with(
                "reactions",
                json!([{"key": "가".repeat(129), "sender": {"name": "n"}}]),
            ),
            with("reactions", json!([{"key": "ok", "sender": {}}])),
            with("reactions", json!([{"key": "ok"}])),
            with(
                "reactions",
                json!([{"key": "ok", "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00"}]),
            ),
            with("edited_ts", json!("yesterday")),
            with("edited_ts", json!("2026-11-27T19:35:00")),
        ];
        for bad in bad_records {
            let store = Store::open_in_memory().unwrap();
            let report = ingest(
                &store,
                &Fake::new(vec![item("1", "하나"), cursor(1), bad.clone()]),
            );
            assert!(report.error.is_some(), "{bad}");
            assert!(
                report.error.as_ref().unwrap().contains("item \"2\""),
                "{:?}",
                report.error
            );
            assert_eq!(texts(&store), ["하나"], "{bad}");
        }

        let store = Store::open_in_memory().unwrap();
        let key = "가".repeat(128);
        let report = ingest(
            &store,
            &Fake::new(vec![with(
                "reactions",
                json!([{"key": key, "sender": {"name": "n"}}]),
            )]),
        );
        assert_eq!(report.error, None);
        assert_eq!(count(&store, "SELECT count(*) FROM item_reactions"), 1);
    }

    #[test]
    fn an_empty_text_is_accepted() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(ingest(&store, &Fake::new(vec![item("1", "")])).error, None);
        assert_eq!(texts(&store), [""]);
    }

    #[test]
    fn a_source_keeps_the_plugin_and_kind_it_was_created_with() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), cursor(1)]));
        for (name, kind) in [("other", "chat"), ("fake", "email")] {
            let mut imposter = Fake::new(vec![item("2", "둘"), cursor(9)]);
            imposter.describe.name = name.to_string();
            imposter.describe.kind = kind.to_string();
            let report = ingest(&store, &imposter);
            assert!(report.error.is_some(), "{name} {kind}");
            assert!(
                imposter.cursors_seen.borrow().is_empty(),
                "fetch is not called"
            );
        }
        assert_eq!(texts(&store), ["하나"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
    }

    #[test]
    fn restrictions_of_the_source_and_of_items_are_stored_and_only_added() {
        let store = Store::open_in_memory().unwrap();
        let mut private = item("1", "하나");
        private["restrictions"] = json!(["hr"]);
        ingest(
            &store,
            &Fake::new(vec![private, item("2", "둘")]).restrictions(&["corp"]),
        );
        let corp = count(
            &store,
            "SELECT 1 << id FROM restrictions WHERE name = 'corp'",
        );
        let hr = count(&store, "SELECT 1 << id FROM restrictions WHERE name = 'hr'");
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().restriction_mask,
            corp
        );
        assert_eq!(
            count(
                &store,
                "SELECT restriction_mask FROM items WHERE src_item_id = '1'"
            ),
            hr
        );
        assert_eq!(
            count(
                &store,
                "SELECT restriction_mask FROM items WHERE src_item_id = '2'"
            ),
            0
        );

        let dropped = Fake::new(vec![item("1", "하나"), item("2", "둘")]);
        ingest(&store, &dropped);
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().restriction_mask,
            corp,
            "a dropped declaration keeps the restriction"
        );
        assert_eq!(
            count(
                &store,
                "SELECT restriction_mask FROM items WHERE src_item_id = '1'"
            ),
            hr
        );

        let reset = IngestOptions {
            reset_restrictions: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(1),
            "chat-main",
            &dropped,
            reset,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().restriction_mask,
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT restriction_mask FROM items WHERE src_item_id = '1'"
            ),
            0
        );
    }

    #[test]
    fn a_bad_describe_is_recorded_as_a_failed_run() {
        let store = Store::open_in_memory().unwrap();
        for (field, value) in [
            ("name", json!("")),
            ("kind", json!("")),
            ("restrictions", json!(["BAD"])),
            ("restrictions", json!(["a".repeat(33)])),
        ] {
            let mut plugin = Fake::new(vec![item("1", "하나")]);
            let mut describe = serde_json::to_value(&plugin.describe).unwrap();
            describe[field] = value;
            plugin.describe = serde_json::from_value(describe).unwrap();
            assert!(ingest(&store, &plugin).error.is_some(), "{field}");
        }
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 0);
        assert_eq!(
            count(&store, "SELECT count(*) FROM sources"),
            0,
            "no source row is created"
        );
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM job_runs WHERE status = 'failed' AND source_id IS NULL"
            ),
            4
        );
    }

    #[test]
    fn a_stored_cursor_that_is_not_json_fails_the_run_without_calling_fetch() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), cursor(1)]));
        let source = store.source("chat-main").unwrap().unwrap().id;
        let tx = store.begin().unwrap();
        tx.set_cursor(source, "{broken").unwrap();
        tx.commit().unwrap();

        let plugin = Fake::new(vec![item("2", "둘")]);
        let report = ingest(&store, &plugin);
        assert!(
            report.error.as_deref().unwrap().contains("stored cursor"),
            "{report:?}"
        );
        assert!(plugin.cursors_seen.borrow().is_empty());
        assert_eq!(texts(&store), ["하나"]);

        let full = IngestOptions {
            full: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(2),
            "chat-main",
            &plugin,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(texts(&store), ["하나", "둘"], "--full is the way out");
    }

    #[test]
    fn the_sixty_fourth_restriction_fails_the_run_and_keeps_what_was_committed() {
        let store = Store::open_in_memory().unwrap();
        let mut records = Vec::new();
        for i in 0..63 {
            let mut restricted = item(&format!("{i}"), "라벨");
            restricted["restrictions"] = json!([format!("l{i}")]);
            records.push(restricted);
        }
        records.push(cursor(63));
        let mut one_more = item("63", "넘침");
        one_more["restrictions"] = json!(["l63"]);
        records.push(one_more);
        let report = ingest(&store, &Fake::new(records));
        assert!(
            report.error.as_deref().unwrap().contains("63 restrictions"),
            "{report:?}"
        );
        assert_eq!(report.items, 63);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 63);
        assert_eq!(count(&store, "SELECT count(*) FROM restrictions"), 63);
    }

    #[test]
    fn the_same_id_twice_in_one_run_keeps_the_last_version() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "처음"), item("1", "나중")]),
        );
        assert_eq!(texts(&store), ["나중"]);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 1);
    }

    #[test]
    fn a_cursor_before_any_item_and_a_null_cursor_value_are_accepted() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::new(vec![
            json!({"type": "cursor", "value": null}),
            item("1", "하나"),
        ]);
        assert_eq!(ingest(&store, &plugin).error, None);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some("null")
        );
        let again = Fake::new(vec![]);
        ingest(&store, &again);
        assert_eq!(again.cursors_seen.borrow()[0], Some(Value::Null));
    }

    #[test]
    fn a_successful_run_is_recorded() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), cursor(1), item("2", "둘")]),
        );
        let (status, source, items_in, error) = last_job(&store);
        assert_eq!(
            (status.as_str(), source, items_in, error),
            ("ok", Some(1), Some(2), None)
        );
        let (stage, trigger, started, finished): (String, String, i64, i64) = store
            .conn()
            .query_row(
                "SELECT stage, trigger, started_at, finished_at FROM job_runs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (stage.as_str(), trigger.as_str(), started, finished),
            ("ingest", "cli", 1_000, 1_000)
        );
    }

    fn log(level: &str, msg: &str) -> Value {
        json!({"type": "log", "level": level, "msg": msg})
    }

    #[test]
    fn a_run_reports_and_records_the_warn_records_its_plugin_wrote() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::new(vec![
            log("info", "reading the export"),
            item("1", "하나"),
            log("warn", "left a line out"),
            cursor(1),
            log("warn", "left a file out"),
            item("2", "둘"),
        ]);
        assert_eq!(
            ingest(&store, &plugin),
            IngestReport {
                items: 2,
                warnings: 2,
                error: None
            }
        );
        assert_eq!(store.last_runs().unwrap()[0].warnings, 2);

        ingest(&store, &Fake::new(vec![item("3", "셋")]));
        assert_eq!(
            store.last_runs().unwrap()[0].warnings,
            0,
            "a run counts its own warnings only"
        );
    }

    #[test]
    fn a_failed_run_keeps_the_warnings_it_counted() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::failing(vec![item("1", "하나"), log("warn", "left a line out")]);
        let report = ingest(&store, &plugin);
        assert_eq!((report.items, report.warnings), (0, 1), "{report:?}");
        assert!(report.error.is_some(), "{report:?}");
        let last = &store.last_runs().unwrap()[0];
        assert_eq!((last.status.as_str(), last.warnings), ("failed", 1));
    }
}
