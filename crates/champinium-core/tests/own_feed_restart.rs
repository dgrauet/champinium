//! A creator's own feed survives a restart: the last signed feed is kept on disk and loaded
//! back into the catalogue when the node is built, so its declarations (title, tags,
//! provenance) are still known and its DHT record is still republished.

use champinium_core::content::cid_for;
use champinium_core::feed::{ChannelMeta, FeedEntry, Provenance, ProvenanceMode};
use champinium_core::identity::load_or_generate;
use champinium_core::moderation::save_cached_list;
use champinium_core::{Blockstore, CoreError, Denylist, Feed, Moderation, Node};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

async fn node(dir: &Path) -> Node {
    let kp = load_or_generate(dir.join("node.key")).unwrap();
    let bs = Blockstore::open(dir.join("blocks")).unwrap();
    Node::with_moderation(kp, bs, Moderation::empty())
        .await
        .unwrap()
}

fn saved_feed(dir: &Path) -> PathBuf {
    dir.join("blocks").join(".own_feed.json")
}

fn saved_seq(dir: &Path) -> PathBuf {
    dir.join("blocks").join(".feed_seq")
}

fn declared(name: &str) -> FeedEntry {
    FeedEntry {
        cid: cid_for(name.as_bytes()).to_string(),
        title: name.to_string(),
        tags: vec!["demo".into()],
        provenance: Provenance {
            mode: ProvenanceMode::Generated,
            tools: vec!["sora".into()],
        },
    }
}

/// `(seq, titles)` of the node's own feed in its catalogue.
fn own(node: &Node) -> Option<(u64, Vec<String>)> {
    node.catalog_entries()
        .into_iter()
        .find(|e| e.issuer == node.peer_id())
        .map(|e| (e.seq, e.items.into_iter().map(|i| i.title).collect()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declarations_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    drop(n);

    let n = node(dir.path()).await;
    let entry = n
        .catalog_entries()
        .into_iter()
        .find(|e| e.issuer == n.peer_id())
        .expect("own feed forgotten after a restart");
    assert_eq!(entry.seq, 1);
    assert_eq!(entry.items[0].title, "a");
    assert_eq!(entry.items[0].tags, vec!["demo"]);
    assert_eq!(entry.items[0].provenance, declared("a").provenance);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_feed_is_republished_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    assert_eq!(n.republish_known_feeds().await.unwrap(), 1, "control");
    drop(n);

    let n = node(dir.path()).await;
    assert_eq!(n.republish_known_feeds().await.unwrap(), 1);
}

/// Crash after the feed was saved, before `.feed_seq`: the saved feed carries its own seq, so
/// that seq is neither lost nor signed twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_before_the_seq_write_does_not_reuse_a_seq() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    n.publish_feed_with(&[declared("b")]).await.unwrap();
    drop(n);
    std::fs::write(saved_seq(dir.path()), "1").unwrap();

    let n = node(dir.path()).await;
    assert_eq!(own(&n), Some((2, vec!["b".into()])));
    n.publish_feed_with(&[declared("c")]).await.unwrap();
    assert_eq!(own(&n), Some((3, vec!["c".into()])));
}

/// Same crash, with the feed removed from the catalogue by a block: the seq still counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seq_of_a_blocked_saved_feed_is_not_reused() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    let me = n.peer_id();
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    n.publish_feed_with(&[declared("b")]).await.unwrap();
    n.block_channel(me).await.unwrap();
    drop(n);
    std::fs::write(saved_seq(dir.path()), "1").unwrap();

    let n = node(dir.path()).await;
    n.unblock_channel(me).unwrap();
    n.publish_feed_with(&[declared("c")]).await.unwrap();
    assert_eq!(own(&n), Some((3, vec!["c".into()])));
}

/// `.feed_seq` ahead of the saved feed (an older version published in between): the saved feed
/// is not the last one, so it must be neither shown nor republished.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outdated_saved_feed_is_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    drop(n);
    std::fs::write(saved_seq(dir.path()), "5").unwrap();

    let n = node(dir.path()).await;
    assert_eq!(own(&n), None);
    assert_eq!(n.republish_known_feeds().await.unwrap(), 0);
    n.publish_feed_with(&[declared("b")]).await.unwrap();
    assert_eq!(own(&n), Some((6, vec!["b".into()])));
}

/// None of these files may stop the node from starting, nor be loaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unusable_saved_feed_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    let me = n.peer_id();
    drop(n);
    let good = std::fs::read_to_string(saved_feed(dir.path())).unwrap();

    let stranger = libp2p::identity::Keypair::generate_ed25519();
    let foreign = Feed::build_signed(&stranger, 9, &[cid_for(b"x")]).unwrap();
    let foreign_peer = stranger.public().to_peer_id();
    let cases = [
        ("truncated", good[..good.len() / 2].to_string()),
        ("empty", String::new()),
        ("tampered", good.replace("generated", "captured")),
        ("foreign", foreign.to_json().unwrap()),
    ];
    for (name, content) in cases {
        std::fs::write(saved_feed(dir.path()), content).unwrap();
        let n = node(dir.path()).await;
        let issuers: Vec<_> = n.catalog_entries().iter().map(|e| e.issuer).collect();
        assert!(!issuers.contains(&me), "{name}: loaded");
        assert!(!issuers.contains(&foreign_peer), "{name}: foreign loaded");
    }

    // Control: the untouched file is loaded.
    std::fs::write(saved_feed(dir.path()), good).unwrap();
    assert_eq!(own(&node(dir.path()).await), Some((1, vec!["a".into()])));
}

/// A publication that cannot be remembered is refused, and leaves no trace: signing it anyway
/// would lose its declarations at the next restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_that_cannot_be_saved_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    // A directory in place of the file: the atomic rename fails on every OS.
    let path = saved_feed(dir.path());
    let good = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    assert!(n.publish_feed_with(&[declared("b")]).await.is_err());
    assert_eq!(own(&n), Some((1, vec!["a".into()])));

    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, good).unwrap();
    n.publish_feed_with(&[declared("c")]).await.unwrap();
    assert_eq!(own(&n), Some((2, vec!["c".into()])));
}

/// The key of this node is banned by a list cached on disk: its saved feed goes through the
/// startup purge like any other issuer of the catalogue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn banned_own_key_is_purged_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("blocks");
    let n = node(dir.path()).await;
    let me = n.peer_id();
    n.add(b"a").await.unwrap();
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    drop(n);

    let editor = libp2p::identity::Keypair::generate_ed25519();
    let list =
        Denylist::build_signed("test", "2026-12-22T00:00:00Z", &editor, 1, &[], &[me]).unwrap();
    save_cached_list(&root, &list).unwrap();
    let editors = serde_json::to_string(&[editor.public().to_peer_id().to_string()]).unwrap();
    std::fs::write(root.join(".denylist_issuers"), editors).unwrap();

    let n = node(dir.path()).await;
    assert_eq!(own(&n), None, "banned feed loaded");
    assert!(!n.blockstore().has(&cid_for(b"a")), "banned stock kept");
}

/// Same without any denylist: a channel blocked locally is not loaded back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locally_blocked_own_key_is_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    n.block_channel(n.peer_id()).await.unwrap();
    assert_eq!(own(&n), None, "control: the live block removes the feed");
    drop(n);

    assert_eq!(own(&node(dir.path()).await), None);
}

/// "Never published" and "published, but the feed is not known here" must not look the same:
/// the second is what a data directory created before the feed was saved gives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_feed_tells_unknown_from_never_published() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    assert!(n.own_feed().unwrap().is_none(), "never published");
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    assert_eq!(n.own_feed().unwrap().unwrap().entries[0].title, "a");
    drop(n);

    std::fs::remove_file(saved_feed(dir.path())).unwrap();
    std::fs::write(saved_seq(dir.path()), "4").unwrap();
    let n = node(dir.path()).await;
    let unknown = |n: &Node| matches!(n.own_feed(), Err(CoreError::OwnFeedUnknown { seq: 4 }));
    assert!(unknown(&n), "legacy directory");

    // An older version heard from the network does not answer the question either.
    let kp = load_or_generate(dir.path().join("node.key")).unwrap();
    let old = Feed::build_signed(&kp, 3, &[cid_for(b"old")]).unwrap();
    assert!(n.apply_feed_unchecked_for_tests(old).unwrap());
    assert!(unknown(&n), "outdated feed taken for the last one");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_feed_is_refused_when_the_key_is_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    n.block_channel(n.peer_id()).await.unwrap();
    assert!(matches!(n.own_feed(), Err(CoreError::Moderated(_))));
}

/// Changing the profile signs the current entries again: an outdated feed must not come back
/// under a newer seq that way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_change_does_not_resign_an_outdated_feed() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    drop(n);
    std::fs::write(saved_seq(dir.path()), "4").unwrap();
    let n = node(dir.path()).await;
    let kp = load_or_generate(dir.path().join("node.key")).unwrap();
    let old = Feed::build_signed(&kp, 3, &[cid_for(b"old")]).unwrap();
    n.apply_feed_unchecked_for_tests(old).unwrap();

    let meta = ChannelMeta {
        name: "renamed".into(),
        ..Default::default()
    };
    n.set_channel_profile(meta).await.unwrap();
    assert_eq!(n.channel_profile().name, "renamed");
    assert_eq!(own(&n).unwrap().0, 3, "outdated feed signed again");
}

/// The same identity published from elsewhere: the next seq starts from the highest one seen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_seq_follows_the_highest_one_seen() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    let kp = load_or_generate(dir.path().join("node.key")).unwrap();
    let newer = Feed::build_signed(&kp, 9, &[cid_for(b"elsewhere")]).unwrap();
    assert!(n.apply_feed_unchecked_for_tests(newer).unwrap());
    n.publish_feed_with(&[declared("b")]).await.unwrap();
    assert_eq!(own(&n), Some((10, vec!["b".into()])));
}

/// Publishes from `dir` to a peer that keeps the DHT record, then forgets the saved feed.
/// Returns the peer, its address and the seq it holds.
async fn feed_known_only_to_a_peer(
    dir: &Path,
    peer_dir: &Path,
) -> (Node, champinium_core::Multiaddr, u64) {
    let peer = node(peer_dir).await;
    let addr = peer
        .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
        .await
        .unwrap();
    let addr: champinium_core::Multiaddr =
        format!("{addr}/p2p/{}", peer.peer_id()).parse().unwrap();

    let n = node(dir).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    n.connect(addr.clone()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while peer.fetch_feed(n.peer_id()).await.unwrap().is_none() {
        assert!(Instant::now() < deadline, "setup: record never stored");
        n.republish_known_feeds().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let seq = own(&n).unwrap().0;
    drop(n);
    std::fs::remove_file(saved_feed(dir)).unwrap();
    (peer, addr, seq)
}

/// Asks the network for the node's own feed until an answer comes back.
async fn fetch_own(n: &Node, peer: champinium_core::Multiaddr) -> Feed {
    n.connect(peer).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(Some(feed)) = n.fetch_feed(n.peer_id()).await {
            return feed;
        }
        assert!(Instant::now() < deadline, "own feed never found");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A data directory without a saved feed gets it back from a peer that kept the DHT record,
/// once and for all: the next start is offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn own_feed_recovered_from_the_network_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let peer_dir = tempfile::tempdir().unwrap();
    let (_peer, addr, seq) = feed_known_only_to_a_peer(dir.path(), peer_dir.path()).await;

    let n = node(dir.path()).await;
    assert!(n.own_feed().is_err(), "setup: feed unknown");
    fetch_own(&n, addr).await;
    assert!(n.own_feed().unwrap().is_some());
    drop(n);

    let n = node(dir.path()).await;
    let feed = n.own_feed().unwrap().unwrap();
    assert_eq!(feed.seq, seq);
    assert_eq!(feed.entries[0].provenance, declared("a").provenance);
}

/// The network only has an older version: it is not the last feed, and the seq must not go
/// back to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn outdated_feed_from_the_network_is_not_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let peer_dir = tempfile::tempdir().unwrap();
    let (_peer, addr, seq) = feed_known_only_to_a_peer(dir.path(), peer_dir.path()).await;
    let last = seq + 5;
    std::fs::write(saved_seq(dir.path()), last.to_string()).unwrap();

    let n = node(dir.path()).await;
    assert_eq!(fetch_own(&n, addr).await.seq, seq);
    assert!(matches!(n.own_feed(), Err(CoreError::OwnFeedUnknown { seq }) if seq == last));
    assert!(!saved_feed(dir.path()).exists());
    n.publish_feed_with(&[declared("b")]).await.unwrap();
    assert_eq!(own(&n).unwrap().0, last + 1);
}

/// A feed its own peers would refuse must not replace the last good one on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_publication_keeps_the_saved_feed() {
    let dir = tempfile::tempdir().unwrap();
    let n = node(dir.path()).await;
    n.publish_feed_with(&[declared("a")]).await.unwrap();
    let mut bad = declared("b");
    bad.title = "t".repeat(champinium_core::feed::MAX_TITLE_LEN + 1);
    assert!(n.publish_feed_with(&[bad]).await.is_err());
    drop(n);

    assert_eq!(own(&node(dir.path()).await), Some((1, vec!["a".into()])));
}
