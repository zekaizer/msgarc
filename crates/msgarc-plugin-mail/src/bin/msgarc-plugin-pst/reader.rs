//! An open PST file, and the boundary that turns a panic of the reader into an error.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use outlook_pst::messaging::attachment::{AnsiAttachment, Attachment, UnicodeAttachment};
use outlook_pst::messaging::message::{AnsiMessage, Message, UnicodeMessage};
use outlook_pst::messaging::store::{AnsiStore, Store, UnicodeStore};
use outlook_pst::ndb::node_id::NodeId;
use outlook_pst::{AnsiPstFile, UnicodePstFile};

/// An open PST file. The reader gives the data of an attachment for the concrete formats only.
pub(crate) enum Pst {
    Unicode(Rc<UnicodeStore>),
    Ansi(Rc<AnsiStore>),
}

impl Pst {
    pub(crate) fn open(file: &Path) -> Result<Pst, String> {
        let opened = match UnicodePstFile::open(file) {
            Ok(pst) => UnicodeStore::read(Rc::new(pst)).map(Pst::Unicode),
            Err(_) => AnsiPstFile::open(file)
                .and_then(|pst| AnsiStore::read(Rc::new(pst)))
                .map(Pst::Ansi),
        };
        opened.map_err(|e| format!("{}: not a readable PST file: {e}", file.display()))
    }

    pub(crate) fn store(&self) -> Rc<dyn Store> {
        match self {
            Pst::Unicode(store) => store.clone(),
            Pst::Ansi(store) => store.clone(),
        }
    }

    pub(crate) fn message(&self, node: u32) -> std::io::Result<Rc<dyn Message>> {
        let store = self.store();
        let entry = store.properties().make_entry_id(NodeId::from(node))?;
        store.open_message(&entry, None)
    }

    pub(crate) fn attachment(
        &self,
        message: u32,
        node: u32,
    ) -> std::io::Result<Rc<dyn Attachment>> {
        let entry = self
            .store()
            .properties()
            .make_entry_id(NodeId::from(message))?;
        let node = NodeId::from(node);
        // Without properties: the message is opened for its attachment only.
        Ok(match self {
            Pst::Unicode(store) => {
                let message = UnicodeMessage::read(store.clone(), &entry, Some(&[]))?;
                UnicodeAttachment::read(message, node, None)?
            }
            Pst::Ansi(store) => {
                let message = AnsiMessage::read(store.clone(), &entry, Some(&[]))?;
                AnsiAttachment::read(message, node, None)?
            }
        })
    }
}

/// Why a read of the PST reader panicked. outlook-pst indexes without bounds checks where a broken
/// file says where its data lies.
const BROKEN: &str = "the reader failed on broken data";

/// A PST file whose reads turn a panic of the reader into an error. A panic leaves the reader's lock
/// poisoned, so the file is opened again after one.
pub(crate) struct Guarded {
    file: PathBuf,
    pub(crate) pst: Pst,
}

impl Guarded {
    pub(crate) fn open(file: &Path) -> Result<Guarded, String> {
        let pst = std::panic::catch_unwind(|| Pst::open(file)).unwrap_or_else(|_| {
            Err(format!(
                "{}: not a readable PST file: {BROKEN}",
                file.display()
            ))
        })?;
        Ok(Guarded {
            file: file.to_path_buf(),
            pst,
        })
    }

    pub(crate) fn read<T>(
        &mut self,
        read: impl FnOnce(&Pst) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        std::panic::catch_unwind(AssertUnwindSafe(|| read(&self.pst))).unwrap_or_else(|_| {
            if let Ok(Ok(pst)) = std::panic::catch_unwind(|| Pst::open(&self.file)) {
                self.pst = pst;
            }
            Err(std::io::Error::other(BROKEN))
        })
    }
}
