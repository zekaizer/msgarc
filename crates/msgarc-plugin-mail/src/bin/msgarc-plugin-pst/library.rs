//! Reading again what a ref of `fetch` names.

use std::collections::HashMap;
use std::path::PathBuf;

use msgarc_protocol::Missing;
use outlook_pst::messaging::attachment::AttachmentData;

use crate::reader::Guarded;
use crate::{Config, files, identity, item};

/// Reads again what the refs of `fetch` name: `<file key>:<message>` the text of a mail, and
/// `<file key>:<message>:<attachment>` the data of an attachment, the last two as node ids.
pub(crate) struct Library<'a> {
    config: &'a Config,
    /// The files of the configuration by key, listed when the first ref comes.
    files: Option<HashMap<String, PathBuf>>,
    open: HashMap<String, Guarded>,
}

/// Why a ref cannot be read. The reason names no file.
pub(crate) type Unread = (Missing, String);

impl Library<'_> {
    pub(crate) fn new(config: &Config) -> Library<'_> {
        Library {
            config,
            files: None,
            open: HashMap::new(),
        }
    }

    fn pst(&mut self, key: &str) -> Result<&mut Guarded, Unread> {
        if self.open.contains_key(key) {
            return Ok(self.open.get_mut(key).expect("looked up above"));
        }
        let config = self.config;
        let files = self.files.get_or_insert_with(|| {
            // One path that is away does not hide the files of the others.
            config
                .paths
                .iter()
                .filter_map(|path| files(std::slice::from_ref(path), config.recursive).ok())
                .flatten()
                .filter_map(|file| Some((identity(&file).ok()?, file)))
                .collect()
        });
        let unavailable = |msg: &str| (Missing::Unavailable, msg.to_string());
        let file = files
            .get(key)
            .ok_or_else(|| unavailable("the file is not among the paths, or it changed"))?;
        let pst = Guarded::open(file).map_err(|_| unavailable("the file cannot be read now"))?;
        Ok(self.open.entry(key.to_string()).or_insert(pst))
    }

    pub(crate) fn text(&mut self, reference: &str) -> Result<String, Unread> {
        let (key, message) = reference.split_once(':').unwrap_or((reference, ""));
        let pst = self.pst(key)?;
        let gone = |reason: String| (Missing::Gone, reason);
        let node = message
            .parse()
            .map_err(|_| gone("the ref names no message".to_string()))?;
        let read = pst.read(|pst| Ok(item(&pst.message(node)?, "", "", Vec::new())));
        let (item, _, _) = read
            .map_err(|e| gone(format!("the message is not readable: {e}")))?
            .ok_or_else(|| gone("the message has no time".to_string()))?;
        Ok(item.text)
    }

    /// What `send` gives for the data of the attachment `reference`.
    pub(crate) fn attachment<T>(
        &mut self,
        reference: &str,
        send: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, Unread> {
        let gone = |reason: &str| (Missing::Gone, reason.to_string());
        let mut parts = reference.split(':');
        let pst = self.pst(parts.next().unwrap_or_default())?;
        let mut node = || parts.next().and_then(|part| part.parse().ok());
        let (Some(message), Some(attachment)) = (node(), node()) else {
            return Err(gone("the ref names no attachment"));
        };
        let attachment = pst
            .read(|pst| pst.attachment(message, attachment))
            .map_err(|e| gone(&format!("the attachment is not readable: {e}")))?;
        match attachment.data() {
            Some(AttachmentData::Binary(data)) => Ok(send(data.buffer())),
            _ => Err(gone("the attachment has no data of its own")),
        }
    }
}
