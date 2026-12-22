//! Last feed signed by this node, kept on disk next to the blocks.
//!
//! The catalogue is volatile. Without this copy, a restarted creator no longer knows what it
//! declared (title, tags, provenance) and stops republishing its own feed.
//!
//! The feed carries its own `seq`, so its atomic write is the commit point of a publication:
//! `.feed_seq` is written after it. A crash between the two leaves a saved feed that is ahead,
//! which [`load`] resolves by taking the highest `seq`. The other way round (`.feed_seq` ahead)
//! means that the saved feed is not the last one, so it is not used.

use crate::error::{CoreError, Result as CoreResult};
use crate::feed::Feed;
use libp2p::PeerId;
use std::io::Write;
use std::path::{Path, PathBuf};

fn feed_path(root: &Path) -> PathBuf {
    root.join(".own_feed.json")
}

fn seq_path(root: &Path) -> PathBuf {
    root.join(".feed_seq")
}

fn write_atomic(root: &Path, path: &Path, bytes: &[u8]) -> CoreResult<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| CoreError::Io(e.error))?;
    Ok(())
}

/// Saves a feed just signed by this node, then its `seq`. On error the feed is not saved and
/// must not be published.
pub(crate) fn save(root: &Path, feed: &Feed) -> CoreResult<()> {
    write_atomic(root, &feed_path(root), feed.to_json()?.as_bytes())?;
    // Not fatal: the saved feed already carries this seq.
    if let Err(e) = write_atomic(root, &seq_path(root), feed.seq.to_string().as_bytes()) {
        tracing::warn!("saving the feed seq failed: {e}");
    }
    Ok(())
}

/// Last `seq` used by this node (0 if it never published) and the matching feed, if it is
/// known. A missing, damaged, foreign or outdated file is ignored, never an error: it must not
/// prevent the node from starting.
pub(crate) fn load(root: &Path, me: &PeerId) -> (u64, Option<Feed>) {
    let seq = std::fs::read_to_string(seq_path(root))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let bytes = match std::fs::read(feed_path(root)) {
        Ok(bytes) => bytes,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("saved feed unreadable: {e}");
            }
            return (seq, None);
        }
    };
    match check(&bytes, me) {
        Ok(feed) if feed.seq >= seq => (feed.seq, Some(feed)),
        Ok(feed) => {
            tracing::warn!("saved feed ignored: seq {} but {seq} was used", feed.seq);
            (seq, None)
        }
        Err(e) => {
            tracing::warn!("saved feed ignored: {e}");
            (seq, None)
        }
    }
}

fn check(bytes: &[u8], me: &PeerId) -> CoreResult<Feed> {
    let feed = Feed::from_json(bytes)?;
    feed.verify()?;
    let issuer = feed.issuer_peer_id()?;
    if issuer != *me {
        return Err(CoreError::Identity(format!("feed signed by {issuer}")));
    }
    Ok(feed)
}
