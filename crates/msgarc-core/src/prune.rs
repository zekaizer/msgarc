//! Removal by the user, and what takes the space (ADR 0009).

use serde::{Deserialize, Serialize};

use crate::attachment::{self, AttachmentError, Filter, Selector};
use crate::clock::Clock;
use crate::plugin::Plugin;
use crate::store::Store;

/// What a removal takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// The selected items, with their attachments.
    Items,
    /// The originals of the attachments of the selected items that pass the filter.
    Attachments(Filter),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub target: Target,
    #[serde(default)]
    pub selector: Selector,
    /// Why; it is stored with what was removed and written to the audit log.
    pub reason: String,
    /// Report what would be removed and remove nothing.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub dry_run: bool,
    pub items: i64,
    /// Attachments that went with their item, or whose original was removed.
    pub attachments: i64,
    /// Owned originals that nothing needs any more.
    pub originals: i64,
    /// Their bytes, as the items describe them.
    pub bytes: i64,
    /// Owned originals that another attachment still needs; they stay.
    pub shared: i64,
    /// Originals in files of the user's; nothing is deleted.
    pub referenced: i64,
    /// The bytes the plugins freed. Absent in a dry run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freed: Option<u64>,
    /// Originals that still wait for their plugin, from this removal or an earlier one.
    #[serde(default)]
    pub pending: usize,
    /// Why a plugin did not delete, one text per source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// What the plugins did with the list of originals to discard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drained {
    pub freed: u64,
    pub pending: usize,
    pub problems: Vec<String>,
}

/// The longest reason of a removal.
pub const MAX_REASON_CHARS: usize = 200;

/// Removes what `request` selects, then has the plugins delete the originals that nothing needs.
pub fn prune<P: Plugin>(
    store: &Store,
    clock: &dyn Clock,
    tz: &jiff::tz::TimeZone,
    request: &Request,
    plugin_of: &dyn Fn(&str) -> attachment::Result<P>,
) -> attachment::Result<Report> {
    let reason = request.reason.trim();
    if reason.is_empty()
        || reason.chars().count() > MAX_REASON_CHARS
        || reason.chars().any(char::is_control)
    {
        return Err(AttachmentError::BadArgument(format!(
            "a removal needs a reason of one line, at most {MAX_REASON_CHARS} characters"
        )));
    }
    // Without a condition the whole archive would go.
    let unconditional = match &request.target {
        Target::Items => request.selector.is_empty(),
        Target::Attachments(filter) => request.selector.is_empty() && *filter == Filter::default(),
    };
    if unconditional {
        return Err(AttachmentError::BadArgument(
            "a removal needs at least one condition".to_string(),
        ));
    }
    if crate::cold::selected(store, &request.selector)?.is_some() {
        return Err(AttachmentError::BadArgument(
            "the items of a cold source cannot be removed: its index is built again from the source, which would bring them back"
                .to_string(),
        ));
    }
    let now = clock.now_ms();
    let removal = match &request.target {
        Target::Items => {
            let ids = attachment::items(store, tz, &request.selector)?;
            let tx = store.begin()?;
            let removal = tx.remove_items(&ids, now, reason)?;
            // Dropping the transaction takes everything back.
            if !request.dry_run {
                tx.commit()?;
            }
            removal
        }
        Target::Attachments(filter) => {
            let kept = Filter {
                stored: true,
                ..filter.clone()
            };
            let keys: Vec<(i64, i64)> =
                attachment::find(store, tz, &request.selector, &kept, true, usize::MAX)?
                    .into_iter()
                    .map(|row| (row.item_id, row.pos))
                    .collect();
            let tx = store.begin()?;
            let removal = tx.remove_attachments(&keys, now, reason)?;
            if !request.dry_run {
                tx.commit()?;
            }
            removal
        }
    };
    let mut report = Report {
        dry_run: request.dry_run,
        items: removal.items,
        attachments: removal.attachments,
        originals: removal.originals,
        bytes: removal.bytes,
        shared: removal.shared,
        referenced: removal.referenced,
        ..Report::default()
    };
    if !request.dry_run {
        let drained = drain(store, None, plugin_of)?;
        report.freed = Some(drained.freed);
        report.pending = drained.pending;
        report.problems = drained.problems;
    }
    Ok(report)
}

/// Sends the list of originals to discard to their plugins, for `only` this source or for all.
/// What a plugin deleted leaves the list; what it could not stays for the next time.
pub fn drain<P: Plugin>(
    store: &Store,
    only: Option<&str>,
    plugin_of: &dyn Fn(&str) -> attachment::Result<P>,
) -> crate::Result<Drained> {
    let mut drained = Drained::default();
    let mut sources: Vec<(i64, String)> = store
        .discards()?
        .into_iter()
        .map(|(id, name, _)| (id, name))
        .collect();
    sources.dedup();
    for (id, name) in sources {
        if only.is_some_and(|only| only != name) {
            drained.pending += store
                .discards()?
                .iter()
                .filter(|(source, _, _)| *source == id)
                .count();
            continue;
        }
        // An ingest since the removal may have brought an original back into use.
        let tx = store.begin()?;
        tx.keep_needed_discards(id)?;
        tx.commit()?;
        let hashes: Vec<String> = store
            .discards()?
            .into_iter()
            .filter(|(source, _, _)| *source == id)
            .map(|(_, _, hash)| hash)
            .collect();
        if hashes.is_empty() {
            continue;
        }
        let plugin = match plugin_of(&name) {
            Ok(plugin) => plugin,
            Err(error) => {
                drained.pending += hashes.len();
                drained.problems.push(format!("source {name:?}: {error}"));
                continue;
            }
        };
        for (sent, batch) in hashes.chunks(DISCARD_BATCH).enumerate() {
            match plugin.discard(batch) {
                Ok(bytes) => {
                    // A crash before this commit sends the batch again; the plugin then frees nothing.
                    let tx = store.begin()?;
                    tx.forget_discards(id, batch)?;
                    tx.commit()?;
                    drained.freed = drained.freed.saturating_add(bytes);
                }
                Err(error) => {
                    drained.pending += hashes.len() - sent * DISCARD_BATCH;
                    drained.problems.push(format!("source {name:?}: {error}"));
                    break;
                }
            }
        }
    }
    Ok(drained)
}

/// Hashes in one `discard` request; its line stays far below the 8 MB of the protocol.
const DISCARD_BATCH: usize = 10_000;

/// What `usage` groups the attachments by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum By {
    Source,
    Sender,
    Folder,
    Mime,
    /// The month of the item, `YYYY-MM` in the local time zone.
    Month,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    pub key: String,
    /// Items with an attachment.
    pub items: i64,
    pub attachments: i64,
    /// Attachments whose original a plugin owns.
    pub kept: i64,
    /// The bytes of those originals. An original that several attachments share counts for each.
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// The groups with the most bytes first, `limit` at most.
    pub rows: Vec<UsageRow>,
    /// Every selected attachment, also those of groups beyond the limit.
    pub total: UsageRow,
}

/// The attachments of the selected items by group.
pub fn usage(
    store: &Store,
    tz: &jiff::tz::TimeZone,
    selector: &Selector,
    by: By,
    limit: usize,
) -> attachment::Result<Usage> {
    let rows = attachment::find(store, tz, selector, &Filter::default(), true, usize::MAX)?;
    let mut groups: std::collections::HashMap<String, (UsageRow, std::collections::HashSet<i64>)> =
        std::collections::HashMap::new();
    let mut total = UsageRow {
        key: "total".to_string(),
        ..UsageRow::default()
    };
    let mut items = std::collections::HashSet::new();
    for row in rows {
        let key = match by {
            By::Source => Some(row.source.clone()),
            By::Sender => row.sender.clone(),
            By::Folder => row.folder.clone(),
            By::Mime => row.mime.clone(),
            // `ts` is RFC 3339 in the time zone asked for: its first seven characters are the month.
            By::Month => row.ts.get(..7).map(str::to_string),
        }
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| "(none)".to_string());
        let owned = row.stored.as_deref() == Some("owned");
        let bytes = if owned { row.size.unwrap_or(0) } else { 0 };
        let (group, seen) = groups.entry(key.clone()).or_insert_with(|| {
            let row = UsageRow {
                key,
                ..UsageRow::default()
            };
            (row, std::collections::HashSet::new())
        });
        for (counted, first) in [
            (&mut *group, seen.insert(row.item_id)),
            (&mut total, items.insert(row.item_id)),
        ] {
            counted.items += i64::from(first);
            counted.attachments += 1;
            counted.kept += i64::from(owned);
            counted.bytes = counted.bytes.saturating_add(bytes);
        }
    }
    let mut rows: Vec<UsageRow> = groups.into_values().map(|(row, _)| row).collect();
    rows.sort_by(|a, b| (b.bytes, b.attachments, &a.key).cmp(&(a.bytes, a.attachments, &b.key)));
    rows.truncate(limit);
    Ok(Usage { rows, total })
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    use msgarc_protocol::{Attachment, Stored};

    use super::*;
    use crate::plugin::{Describe, Missing, Record, Value};
    use crate::store::{NewItem, Upsert};

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// The copies a plugin owns, by hash; `down` makes it fail as an unreachable one does.
    #[derive(Default)]
    struct Copies {
        held: RefCell<BTreeMap<String, u64>>,
        down: Cell<bool>,
        asked: RefCell<Vec<Vec<String>>>,
    }

    impl Plugin for &Copies {
        fn describe(&self) -> crate::Result<Describe> {
            unreachable!()
        }

        fn fetch(
            &self,
            _cursor: Option<&Value>,
            _sink: &mut dyn FnMut(Record) -> crate::Result<()>,
        ) -> crate::Result<()> {
            unreachable!()
        }

        fn attachment(
            &self,
            _reference: &str,
            _sink: &mut dyn FnMut(&[u8]) -> crate::Result<()>,
        ) -> crate::Result<Option<(Missing, String)>> {
            unreachable!()
        }

        fn discard(&self, hashes: &[String]) -> crate::Result<u64> {
            if self.down.get() {
                return Err(crate::Error::Plugin(crate::plugin::PluginError::Exit(
                    Some(1),
                )));
            }
            self.asked.borrow_mut().push(hashes.to_vec());
            let mut held = self.held.borrow_mut();
            Ok(hashes.iter().filter_map(|hash| held.remove(hash)).sum())
        }

        fn annotate(
            &self,
            _items: &[crate::plugin::Item],
        ) -> crate::Result<Vec<crate::plugin::Annotated>> {
            unreachable!("a removal annotates nothing")
        }
    }

    fn hash(bytes: &[u8]) -> String {
        blake3::hash(bytes).to_hex().to_string()
    }

    fn owned(name: &str, mime: &str, bytes: &[u8]) -> Attachment {
        Attachment {
            name: name.to_string(),
            mime: Some(mime.to_string()),
            size: Some(bytes.len() as u64),
            stored: Some(Stored::Owned),
            reference: Some(hash(bytes)),
            hash: Some(hash(bytes)),
            ..Default::default()
        }
    }

    fn mail(
        id: &str,
        ts_ms: i64,
        sender: &str,
        folder: &str,
        attachments: Vec<Attachment>,
    ) -> NewItem {
        NewItem {
            container_aliases: Vec::new(),
            reference: None,
            src_item_id: id.to_string(),
            container_id: format!("thread-{id}"),
            container_name: None,
            sender_id: None,
            sender_name: sender.to_string(),
            ts_ms,
            seq: None,
            title: Some("제목".to_string()),
            text: "본문".to_string(),
            reply_to: None,
            attachments,
            extra: None,
            recipients: vec![],
            folder: Some(folder.to_string()),
            restriction_mask: 0,
            category: None,
            edited_ms: None,
            reactions: None,
        }
    }

    const BANNER: &[u8] = b"banner banner";
    const COUPON: &[u8] = b"coupon";
    const PLAN: &[u8] = b"the plan";

    /// Source `mail`: 1 Shop (banner, coupon), 2 Shop (banner), 3 Kim (plan, and a price list in a
    /// file of the user's). Source `news`: 4 Shop (banner). The plugins hold every owned copy.
    fn archive() -> (Store, Copies, Copies) {
        let store = Store::open_in_memory().unwrap();
        let mail_source = store.create_source("mail", "email", "imap", 0).unwrap().id;
        let news_source = store.create_source("news", "email", "imap", 0).unwrap().id;
        let price = Attachment {
            name: "price.xlsx".to_string(),
            size: Some(900),
            stored: Some(Stored::Referenced),
            reference: Some("files/price.xlsx".to_string()),
            ..Default::default()
        };
        let tx = store.begin().unwrap();
        let month = 31 * 24 * 3600 * 1000;
        for (source, item) in [
            (
                mail_source,
                mail(
                    "m1",
                    1_000,
                    "Shop News",
                    "Promotions",
                    vec![
                        owned("banner.jpg", "image/jpeg", BANNER),
                        owned("coupon.pdf", "application/pdf", COUPON),
                    ],
                ),
            ),
            (
                mail_source,
                mail(
                    "m2",
                    2_000,
                    "Shop News",
                    "Promotions",
                    vec![owned("banner.jpg", "image/jpeg", BANNER)],
                ),
            ),
            (
                mail_source,
                mail(
                    "m3",
                    month + 3_000,
                    "Kim Minsu",
                    "INBOX",
                    vec![owned("plan.pdf", "application/pdf", PLAN), price],
                ),
            ),
            (
                news_source,
                mail(
                    "n1",
                    month + 4_000,
                    "Shop News",
                    "INBOX",
                    vec![owned("banner.jpg", "image/jpeg", BANNER)],
                ),
            ),
        ] {
            tx.upsert_item(source, &item, 0, false).unwrap();
        }
        tx.commit().unwrap();
        let copies = |list: &[&[u8]]| Copies {
            held: RefCell::new(
                list.iter()
                    .map(|bytes| (hash(bytes), bytes.len() as u64))
                    .collect(),
            ),
            ..Copies::default()
        };
        (store, copies(&[BANNER, COUPON, PLAN]), copies(&[BANNER]))
    }

    fn request(target: Target, selector: Selector) -> Request {
        Request {
            target,
            selector,
            reason: "advertising".to_string(),
            dry_run: false,
        }
    }

    fn shop() -> Selector {
        Selector {
            sender: Some("shop".to_string()),
            source: vec!["mail".to_string()],
            ..Default::default()
        }
    }

    fn run(
        store: &Store,
        mail: &Copies,
        news: &Copies,
        request: &Request,
    ) -> attachment::Result<Report> {
        prune(
            store,
            &FixedClock(50),
            &jiff::tz::TimeZone::UTC,
            request,
            &|source| Ok(if source == "mail" { mail } else { news }),
        )
    }

    #[test]
    fn a_dry_run_reports_and_removes_nothing() {
        let (store, mail, news) = archive();
        let mut dry = request(Target::Items, shop());
        dry.dry_run = true;
        let report = run(&store, &mail, &news, &dry).unwrap();
        assert_eq!(
            report,
            Report {
                dry_run: true,
                items: 2,
                attachments: 3,
                originals: 2,
                bytes: (BANNER.len() + COUPON.len()) as i64,
                ..Report::default()
            }
        );
        assert_eq!(mail.held.borrow().len(), 3);
        assert!(mail.asked.borrow().is_empty());
        let texts: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM items WHERE text <> '' AND removed_at IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(texts, 4);
        assert!(store.discards().unwrap().is_empty());
    }

    #[test]
    fn removed_items_free_the_originals_that_only_they_had() {
        let (store, mail, news) = archive();
        let report = run(&store, &mail, &news, &request(Target::Items, shop())).unwrap();
        assert_eq!(
            report,
            Report {
                items: 2,
                attachments: 3,
                originals: 2,
                bytes: (BANNER.len() + COUPON.len()) as i64,
                freed: Some((BANNER.len() + COUPON.len()) as u64),
                ..Report::default()
            }
        );
        assert_eq!(
            mail.held.borrow().keys().cloned().collect::<Vec<_>>(),
            [hash(PLAN)]
        );
        assert_eq!(
            news.held.borrow().len(),
            1,
            "the copy of another source is its own"
        );
        assert!(store.discards().unwrap().is_empty());
        assert_eq!(
            attachment::items(&store, &jiff::tz::TimeZone::UTC, &Selector::default()).unwrap(),
            [3, 4]
        );
    }

    #[test]
    fn an_item_deleted_at_its_source_is_removed_with_its_originals_for_good() {
        let (store, mail, news) = archive();
        let tz = jiff::tz::TimeZone::UTC;
        let tx = store.begin().unwrap();
        assert!(tx.delete_item(1, "m3", 40).unwrap());
        tx.commit().unwrap();
        let kim = Selector {
            sender: Some("kim".to_string()),
            ..Default::default()
        };
        assert_eq!(
            usage(&store, &tz, &kim, By::Sender, 10).unwrap().rows,
            [UsageRow {
                key: "Kim Minsu".to_string(),
                items: 1,
                attachments: 2,
                kept: 1,
                bytes: PLAN.len() as u64,
            }],
            "its attachments still take the space"
        );
        let mut originals = request(Target::Attachments(Filter::default()), kim.clone());
        originals.dry_run = true;
        assert_eq!(
            run(&store, &mail, &news, &originals).unwrap(),
            Report {
                dry_run: true,
                attachments: 2,
                originals: 1,
                bytes: PLAN.len() as i64,
                referenced: 1,
                ..Report::default()
            }
        );
        let report = run(&store, &mail, &news, &request(Target::Items, kim.clone())).unwrap();
        assert_eq!(
            report,
            Report {
                items: 1,
                attachments: 2,
                originals: 1,
                bytes: PLAN.len() as i64,
                referenced: 1,
                freed: Some(PLAN.len() as u64),
                ..Report::default()
            }
        );
        assert!(!mail.held.borrow().contains_key(&hash(PLAN)));

        // The source sends the item again, and its plugin kept the plan once more.
        mail.held.borrow_mut().insert(hash(PLAN), PLAN.len() as u64);
        let month = 31 * 24 * 3600 * 1000;
        let again = super::tests::mail(
            "m3",
            month + 3_000,
            "Kim Minsu",
            "INBOX",
            vec![owned("plan.pdf", "application/pdf", PLAN)],
        );
        let tx = store.begin().unwrap();
        assert_eq!(
            tx.upsert_item(1, &again, 60, false).unwrap(),
            Upsert::Removed
        );
        tx.commit().unwrap();
        let (text, sender, removed_at): (String, Option<String>, Option<i64>) = store
            .conn()
            .query_row(
                "SELECT text, sender_name, removed_at FROM items WHERE id = 3",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((text.as_str(), sender, removed_at), ("", None, Some(50)));
        let three = Selector {
            item: vec![3],
            ..Default::default()
        };
        assert!(attachment::items(&store, &tz, &three).unwrap().is_empty());
        let drained = drain(&store, Some("mail"), &|source| {
            Ok(if source == "mail" { &mail } else { &news })
        })
        .unwrap();
        assert_eq!(drained.freed, PLAN.len() as u64);
    }

    #[test]
    fn removed_originals_leave_the_items_and_keep_what_is_shared_or_not_owned() {
        let (store, mail, news) = archive();
        let images = Filter {
            mime: Some("image/".to_string()),
            ..Filter::default()
        };
        let one = Selector {
            item: vec![1],
            ..Default::default()
        };
        let first = run(
            &store,
            &mail,
            &news,
            &request(Target::Attachments(images.clone()), one),
        )
        .unwrap();
        assert_eq!(
            first,
            Report {
                attachments: 1,
                shared: 1,
                freed: Some(0),
                ..Report::default()
            },
            "item 2 still has the banner"
        );
        assert_eq!(mail.held.borrow().len(), 3);

        let everything = Selector {
            source: vec!["mail".to_string()],
            ..Default::default()
        };
        let second = run(
            &store,
            &mail,
            &news,
            &request(Target::Attachments(Filter::default()), everything),
        )
        .unwrap();
        assert_eq!(
            second,
            Report {
                attachments: 4,
                originals: 3,
                bytes: (BANNER.len() + COUPON.len() + PLAN.len()) as i64,
                referenced: 1,
                freed: Some((BANNER.len() + COUPON.len() + PLAN.len()) as u64),
                ..Report::default()
            }
        );
        assert!(mail.held.borrow().is_empty());
        assert_eq!(
            attachment::items(&store, &jiff::tz::TimeZone::UTC, &Selector::default()).unwrap(),
            [1, 2, 3, 4],
            "the items stay"
        );
    }

    #[test]
    fn a_removal_needs_a_condition_and_a_reason() {
        let (store, mail, news) = archive();
        let refused = |request: Request| match run(&store, &mail, &news, &request) {
            Err(AttachmentError::BadArgument(message)) => message,
            other => panic!("{other:?}"),
        };
        assert!(
            refused(request(Target::Items, Selector::default())).contains("at least one condition")
        );
        assert!(
            refused(request(
                Target::Attachments(Filter::default()),
                Selector::default()
            ))
            .contains("at least one condition")
        );
        for reason in ["", "   ", "two\nlines", &"x".repeat(MAX_REASON_CHARS + 1)] {
            let mut bad = request(Target::Items, shop());
            bad.reason = reason.to_string();
            assert!(refused(bad).contains("reason"), "{reason:?}");
        }
        let mut bad = request(Target::Items, shop());
        bad.selector.from = Some("someday".to_string());
        assert!(refused(bad).contains("is not a date"));
        // A condition on the files alone is one.
        let logos = Filter {
            inline: Some(true),
            ..Filter::default()
        };
        assert_eq!(
            run(
                &store,
                &mail,
                &news,
                &request(Target::Attachments(logos), Selector::default())
            )
            .unwrap()
            .attachments,
            0
        );
        assert_eq!(mail.held.borrow().len(), 3, "nothing was removed");
    }

    #[test]
    fn what_a_plugin_could_not_delete_waits_for_the_next_time() {
        let (store, mail, news) = archive();
        mail.down.set(true);
        let report = run(&store, &mail, &news, &request(Target::Items, shop())).unwrap();
        assert_eq!(
            (report.items, report.originals, report.freed, report.pending),
            (2, 2, Some(0), 2)
        );
        assert_eq!(report.problems.len(), 1);
        assert!(
            report.problems[0].contains("\"mail\""),
            "{:?}",
            report.problems
        );
        assert_eq!(mail.held.borrow().len(), 3);
        assert_eq!(store.discards().unwrap().len(), 2);

        mail.down.set(false);
        let plugin_of = |source: &str| -> attachment::Result<&Copies> {
            Ok(if source == "mail" { &mail } else { &news })
        };
        assert_eq!(
            drain(&store, Some("news"), &plugin_of).unwrap(),
            Drained {
                pending: 2,
                ..Drained::default()
            }
        );
        let drained = drain(&store, Some("mail"), &plugin_of).unwrap();
        assert_eq!(
            drained,
            Drained {
                freed: (BANNER.len() + COUPON.len()) as u64,
                pending: 0,
                problems: vec![]
            }
        );
        assert!(store.discards().unwrap().is_empty());
        assert_eq!(drain(&store, None, &plugin_of).unwrap(), Drained::default());
        assert_eq!(mail.asked.borrow().len(), 1, "an empty list asks no plugin");
    }

    #[test]
    fn an_original_that_is_needed_again_leaves_the_list_unasked() {
        let (store, mail, news) = archive();
        mail.down.set(true);
        run(&store, &mail, &news, &request(Target::Items, shop())).unwrap();
        // A new mail of the source carries the banner again before the plugin could delete it.
        let tx = store.begin().unwrap();
        tx.upsert_item(
            1,
            &super::tests::mail(
                "m9",
                9_000,
                "Lee",
                "INBOX",
                vec![owned("banner.jpg", "image/jpeg", BANNER)],
            ),
            0,
            false,
        )
        .unwrap();
        tx.commit().unwrap();
        mail.down.set(false);
        let drained = drain(&store, None, &|source| {
            Ok(if source == "mail" { &mail } else { &news })
        })
        .unwrap();
        assert_eq!(drained.freed, COUPON.len() as u64);
        assert_eq!(mail.asked.borrow().as_slice(), [vec![hash(COUPON)]]);
        assert!(mail.held.borrow().contains_key(&hash(BANNER)));
    }

    #[test]
    fn byte_counts_stop_at_the_largest_number_rather_than_wrap() {
        let store = Store::open_in_memory().unwrap();
        let mail_source = store.create_source("mail", "email", "imap", 0).unwrap().id;
        let news_source = store.create_source("news", "email", "imap", 0).unwrap().id;
        let huge = |name: &str, bytes: &[u8]| Attachment {
            size: Some(i64::MAX as u64),
            ..owned(name, "application/pdf", bytes)
        };
        let tx = store.begin().unwrap();
        for (source, item) in [
            (
                mail_source,
                mail(
                    "m1",
                    1_000,
                    "Shop News",
                    "Promotions",
                    vec![huge("banner.pdf", BANNER), huge("coupon.pdf", COUPON)],
                ),
            ),
            (
                news_source,
                mail(
                    "n1",
                    2_000,
                    "Shop News",
                    "INBOX",
                    vec![huge("plan.pdf", PLAN)],
                ),
            ),
        ] {
            tx.upsert_item(source, &item, 0, false).unwrap();
        }
        tx.commit().unwrap();
        let copies = |list: &[(&[u8], u64)]| Copies {
            held: RefCell::new(
                list.iter()
                    .map(|(bytes, freed)| (hash(bytes), *freed))
                    .collect(),
            ),
            ..Copies::default()
        };
        let mail = copies(&[(BANNER, u64::MAX), (COUPON, 0)]);
        let news = copies(&[(PLAN, u64::MAX)]);

        let all = Selector::default();
        let total = usage(&store, &jiff::tz::TimeZone::UTC, &all, By::Source, 10)
            .unwrap()
            .total;
        assert_eq!(total.bytes, u64::MAX);
        let everything = Selector {
            sender: Some("shop".to_string()),
            ..Default::default()
        };
        let report = run(&store, &mail, &news, &request(Target::Items, everything)).unwrap();
        assert_eq!(
            (report.originals, report.bytes, report.freed),
            (3, i64::MAX, Some(u64::MAX))
        );
    }

    #[test]
    fn usage_groups_the_attachments_and_their_bytes() {
        let (store, _, _) = archive();
        let tz = jiff::tz::TimeZone::UTC;
        let all = Selector::default();
        let by = |by: By| usage(&store, &tz, &all, by, 10).unwrap();
        let row = |key: &str, items: i64, attachments: i64, kept: i64, bytes: usize| UsageRow {
            key: key.to_string(),
            items,
            attachments,
            kept,
            bytes: bytes as u64,
        };
        let banner = BANNER.len();
        let total = row("total", 4, 6, 5, 3 * banner + COUPON.len() + PLAN.len());
        assert_eq!(
            by(By::Sender),
            Usage {
                rows: vec![
                    row("Shop News", 3, 4, 4, 3 * banner + COUPON.len()),
                    row("Kim Minsu", 1, 2, 1, PLAN.len())
                ],
                total: total.clone()
            }
        );
        assert_eq!(
            by(By::Source).rows,
            [
                row("mail", 3, 5, 4, 2 * banner + COUPON.len() + PLAN.len()),
                row("news", 1, 1, 1, banner)
            ]
        );
        assert_eq!(
            by(By::Folder).rows,
            [
                row("Promotions", 2, 3, 3, 2 * banner + COUPON.len()),
                row("INBOX", 2, 3, 2, banner + PLAN.len())
            ]
        );
        assert_eq!(
            by(By::Mime).rows,
            [
                row("image/jpeg", 3, 3, 3, 3 * banner),
                row("application/pdf", 2, 2, 2, COUPON.len() + PLAN.len()),
                row("(none)", 1, 1, 0, 0)
            ]
        );
        assert_eq!(
            by(By::Month).rows,
            [
                row("1970-01", 2, 3, 3, 2 * banner + COUPON.len()),
                row("1970-02", 2, 3, 2, banner + PLAN.len())
            ]
        );
        let limited = usage(&store, &tz, &all, By::Mime, 1).unwrap();
        assert_eq!(limited.rows.len(), 1);
        assert_eq!(
            limited.total, total,
            "the total covers the groups beyond the limit"
        );
        let shop = usage(&store, &tz, &shop(), By::Source, 10).unwrap();
        assert_eq!(shop.rows, [row("mail", 2, 3, 3, 2 * banner + COUPON.len())]);
    }
}
