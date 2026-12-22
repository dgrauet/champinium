//! Couche P2P (rust-libp2p) — Phase 1 « noyau nu ».
//!
//! Un [`Node`] encapsule un `Swarm` (TCP + Noise + Yamux) avec :
//! - **Kademlia** (provider records : qui détient quel CID) ;
//! - **identify** (échange d'adresses pour peupler la table de routage) ;
//! - **ping** (keep-alive / liveness) ;
//! - un protocole **request-response** `/champinium/block/1.0.0` pour le
//!   transfert de blocs (interim Phase 1 ; bitswap viendra plus tard).
//!
//! L'API publique ([`Node`]) parle au `Swarm` via un canal de commandes ; la
//! boucle d'évènements tourne dans une tâche tokio dédiée.

use crate::blockstore::Blockstore;
use crate::catalog::{Catalog, CatalogEntry, CatalogItem};
#[cfg(feature = "cold-storage")]
use crate::coldstore::ColdStore;
use crate::content::{cid_for, verify};
use crate::error::{CoreError, Result as CoreResult};
use crate::feed::{ChannelMeta, Feed, FeedEntry};
use crate::identity;
use crate::ingest::{self, HlsManifest, HlsSegment};
use crate::moderation::{Applied, Denylist, Moderation};
use crate::own_feed;
use crate::report::{Report, ReportBook, ReportTally};
use crate::seeding::{self, eviction_order, SeedIndex, SeededPublication};
use crate::stream::{self, StreamSession, StreamSessionInfo, StreamStatus};
use cid::Cid;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use libp2p::kad::{
    self,
    store::{MemoryStore, RecordStore},
    GetProvidersOk, GetRecordOk, QueryId, QueryResult, RecordKey,
};
use libp2p::request_response::{self, OutboundRequestId, ProtocolSupport};
use libp2p::swarm::behaviour::toggle::Toggle;
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{dcutr, gossipsub, identify, identity::Keypair, mdns, noise, ping, relay, tcp, yamux};
use libp2p::{Multiaddr, PeerId, StreamProtocol, Swarm};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const BLOCK_PROTOCOL: &str = "/champinium/block/1.0.0";
/// Protocole Kademlia dédié : sans lui, `kad::Config::default()` parle
/// `/ipfs/kad/1.0.0` et le nœud rejoint la DHT IPFS publique dès qu'il croise
/// un pair kubo, mélangeant nos records avec le réseau public. DHT séparée
/// (ADR 0012) ; interop IPFS différée.
const KAD_PROTOCOL: &str = "/champinium/kad/1.0.0";
const IDENTIFY_PROTOCOL: &str = "/champinium/0.1.0";
const FEEDS_TOPIC: &str = "champinium/feeds/v1";
const REPORTS_TOPIC: &str = "champinium/reports/v1";

/// Taille max d'un bloc servi via request-response (un segment HLS = un bloc).
/// Le défaut cbor (10 MiB) est trop bas pour un segment vidéo haute qualité.
const MAX_BLOCK_SIZE: u64 = 64 * 1024 * 1024;
/// Taille max d'une requête de bloc (un CID) — le défaut (1 MiB) suffit large.
const MAX_BLOCK_REQUEST_SIZE: u64 = 4 * 1024;
/// Taille max d'un feed diffusé en gossipsub. Le défaut (64 KiB) plafonne à
/// ~1000 CIDs ; on vise beaucoup plus haut pour un créateur prolifique.
const MAX_FEED_SIZE: usize = 4 * 1024 * 1024;
/// Nombre max de provider records annoncés. Depuis l'annonce par racine
/// (ADR 0012), un manifeste HLS ne coûte plus qu'UN provider record (ses
/// segments ne sont plus annoncés individuellement) ; la valeur reste haute
/// pour couvrir un seeder réel avec beaucoup de publications distinctes.
const MAX_PROVIDED_KEYS: usize = 1_000_000;
/// Nombre max de records DHT stockés localement (feeds d'autres créateurs).
const MAX_DHT_RECORDS: usize = 100_000;
/// Largest Kademlia message this node accepts. libp2p-kad defaults to 16 KiB and only the
/// receiver enforces it: a larger record was dropped on arrival while its publisher saw a
/// success. Sized so that the DHT carries whatever a publication accepts: a feed up to the
/// gossip limit ([`MAX_FEED_SIZE`]), hence also a denylist up to
/// [`crate::moderation::MAX_DENYLIST_SIZE`], plus 64 KiB for the rest of the message (key,
/// closer peers and their addresses).
const MAX_KAD_PACKET_SIZE: usize = MAX_FEED_SIZE + 64 * 1024;
/// Total size of the records stored on behalf of other peers. The store is in memory and only
/// bounds the number of records and the size of each one; signing keys are free, so without
/// this budget [`MAX_KAD_PACKET_SIZE`] would let strangers fill 100,000 x 4 MiB. The value is
/// the ceiling that the 16 KiB packet size used to impose (about 1.6 GB): larger records do not
/// raise the worst case.
const MAX_DHT_STORE_BYTES: usize = MAX_DHT_RECORDS * 16 * 1024;

/// Bootstraps compilés (ADR 0013). Le binaire est la confiance : liste non
/// signée, vide tant qu'aucun bootstrap public n'existe.
const DEFAULT_BOOTSTRAPS: &str = include_str!("../../../bootstrap/default.peers");
/// Borne sur le nombre total de bootstraps (compilés + persistés) qu'un nœud
/// retient — anti-DoS sur `add_bootstrap`, même patron que `MAX_DHT_RECORDS`.
pub const MAX_BOOTSTRAPS: usize = 64;

/// Parse une liste de multiaddrs bootstrap (une par ligne, `#` = commentaire,
/// lignes vides ignorées). Une ligne invalide (multiaddr mal formée, ou sans
/// composant `/p2p/<peerid>`) est journalée et ignorée plutôt que de faire
/// échouer tout le chargement.
fn parse_bootstrap_lines(raw: &str) -> Vec<Multiaddr> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| match l.parse::<Multiaddr>() {
            Ok(a) if split_peer_id(a.clone()).is_ok() => Some(a),
            _ => {
                tracing::warn!("bootstrap ignoré (multiaddr invalide ou sans /p2p/): {l}");
                None
            }
        })
        .collect()
}

/// Bootstraps compilés dans le binaire — voir [`bootstrap/README.md`]
/// (hors crate) pour proposer un bootstrap public.
pub fn compiled_bootstraps() -> Vec<Multiaddr> {
    parse_bootstrap_lines(DEFAULT_BOOTSTRAPS)
}

/// Chemin des bootstraps ajoutés par l'utilisateur, à côté des blocs — même
/// patron que `.subscriptions`.
fn bootstraps_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".bootstraps")
}

/// Charge les bootstraps persistés (vide si absent/illisible — un fichier
/// corrompu ne doit pas empêcher le démarrage). Les entrées individuellement
/// invalides (multiaddr mal formée, ou sans composant `/p2p/<peerid>`) sont
/// journalisées et ignorées plutôt que de faire échouer tout le chargement —
/// même exigence que [`parse_bootstrap_lines`]. Tronqué à [`MAX_BOOTSTRAPS`]
/// (journalisé) : un `.bootstraps` hors-borne (édité à la main, ou par une
/// version antérieure sans la vérification) ne doit pas faire dialer un
/// nombre non borné d'adresses à chaque démarrage.
fn load_bootstraps(blockstore: &Blockstore) -> BTreeSet<Multiaddr> {
    let addrs: Vec<Multiaddr> = std::fs::read_to_string(bootstraps_path(blockstore))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|addrs| {
            addrs
                .into_iter()
                .filter_map(|a| match a.parse::<Multiaddr>() {
                    Ok(addr) if split_peer_id(addr.clone()).is_ok() => Some(addr),
                    _ => {
                        tracing::warn!("bootstrap persisté ignoré (invalide ou sans /p2p/): {a}");
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if addrs.len() > MAX_BOOTSTRAPS {
        tracing::warn!(
            "{} bootstraps persistés, tronqué à {MAX_BOOTSTRAPS}",
            addrs.len()
        );
    }
    addrs.into_iter().take(MAX_BOOTSTRAPS).collect()
}

/// Persiste les bootstraps ajoutés par l'utilisateur (JSON `Vec<String>` trié
/// — `BTreeSet` le garantit).
fn save_bootstraps(blockstore: &Blockstore, set: &BTreeSet<Multiaddr>) -> CoreResult<()> {
    let addrs: Vec<String> = set.iter().map(Multiaddr::to_string).collect();
    let json = serde_json::to_string(&addrs)
        .map_err(|e| CoreError::Network(format!("json bootstraps: {e}")))?;
    std::fs::write(bootstraps_path(blockstore), json)?;
    Ok(())
}
/// Intervalle du suivi actif périodique des channels souscrits (spec channels
/// §2). Surchargeable en test via
/// [`Node::with_moderation_and_follow_interval`] — **pas** via un setter
/// post-construction : `follow_loop` lit `follow_interval` une seule fois par
/// itération, sans jamais céder la main entre temps (zéro `.await`) avant de
/// s'engager sur un `sleep`, donc un setter appelé après coup entre en course
/// avec la toute première lecture. Sous charge (CI), cette course a été
/// perdue en pratique : le `sleep` se figeait sur cette constante de 5 min et
/// le test expirait. D'où l'intervalle passé **au constructeur**, effectif
/// avant même le `tokio::spawn` de la boucle — aucune course possible.
const FOLLOW_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Intervalle du seed proactif des channels souscrits (lot c) : à chaque tic
/// (et à chaque évènement catalogue, cf. `seed_loop`), passe en revue les
/// channels souscrits et complète leurs publications manquantes sous quota.
/// Même leçon que [`FOLLOW_INTERVAL`] : surchargeable au constructeur
/// ([`Node::with_moderation_and_intervals`]), jamais par un setter posé après
/// le `tokio::spawn`.
const SEED_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Intervalle de la maintenance réseau du nœud lui-même : réannonce des
/// racines détenues ([`Node::reprovide_all`]) et republication des feeds
/// connus ([`Node::republish_known_feeds`]). Une heure — ces deux passes
/// existent contre l'expiration des records Kademlia (store de providers
/// volatile, TTL des records de feed), pas contre un changement local, donc
/// un rythme lent suffit et évite d'inonder la DHT.
///
/// Cette maintenance vivait auparavant **uniquement** dans le démon
/// `champinium-seed` : un nœud GUI qui redémarrait ne réannonçait donc jamais
/// ce qu'il seedait, et la longue traîne s'éteignait en silence chez tous les
/// utilisateurs sans démon installé. Elle appartient désormais au nœud, qui la
/// démarre à [`Node::listen`] — jamais à la construction : un nœud qui n'écoute
/// pas n'est joignable par personne, l'annoncer serait un mensonge.
///
/// Même leçon que [`FOLLOW_INTERVAL`] : surchargeable au constructeur
/// ([`Node::with_moderation_and_intervals`]), jamais par un setter posé après
/// le `tokio::spawn`.
pub const REPROVIDE_INTERVAL: Duration = Duration::from_secs(3600);

/// Attente entre deux vérifications de connectivité tant que la maintenance
/// n'a aucun pair à qui annoncer (voir [`maintenance_loop`]). Court exprès :
/// c'est le délai entre la première connexion du nœud et son rattrapage de
/// démarrage.
const MAINTENANCE_PEER_RETRY: Duration = Duration::from_secs(2);

/// Demande d'un bloc par CID (octets du CID).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockRequest(pub Vec<u8>);

/// Réponse : le bloc s'il est détenu, sinon `None`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockResponse(pub Option<Vec<u8>>);

// Rust 1.100 aliases `Infallible` to `!`, so the code `#[derive(NetworkBehaviour)]`
// generates for sub-behaviours whose `ToSwarm` is uninhabited (`Toggle<…>`, relay
// client…) is now flagged by `unreachable_code`, denied in CI. The lint is allowed on
// this module only: it holds the struct and the generated impl, nothing else.
// Upstream: https://github.com/libp2p/rust-libp2p/issues/6600 — remove the module once
// libp2p-swarm-derive stops emitting the unreachable call.
#[allow(unreachable_code)]
mod behaviour {
    use super::*;

    #[derive(NetworkBehaviour)]
    pub(super) struct Behaviour {
        pub(super) kademlia: kad::Behaviour<MemoryStore>,
        pub(super) identify: identify::Behaviour,
        pub(super) ping: ping::Behaviour,
        pub(super) blocks: request_response::cbor::Behaviour<BlockRequest, BlockResponse>,
        pub(super) gossipsub: gossipsub::Behaviour,
        // NAT traversal : client de circuit relay v2 + hole punching DCUtR.
        pub(super) relay_client: relay::client::Behaviour,
        pub(super) dcutr: dcutr::Behaviour,
        /// Découverte locale (réseau physique) — débrayable (tâche 2), défaut
        /// actif pour [`Node::open`] (fronts, CLI) seulement ; inactif sauf
        /// dotfile explicite pour [`Node::new`]/`with_moderation*` (démons,
        /// tests). `Toggle::from(None)` n'ouvre aucun socket multicast.
        pub(super) mdns: Toggle<mdns::tokio::Behaviour>,
    }
}
use behaviour::{Behaviour, BehaviourEvent};

impl Behaviour {
    fn new(key: &Keypair, relay_client: relay::client::Behaviour, mdns_enabled: bool) -> Self {
        let peer_id = key.public().to_peer_id();
        // Filtrage des stores entrants : sans lui, n'importe quel pair peut
        // écraser le record de feed d'autrui chez les nœuds stockeurs (déni de
        // découverte). Les records sont validés dans la boucle d'évènements
        // (voir `EventLoop::handle_inbound_kad_request`).
        let mut kad_cfg = kad::Config::new(StreamProtocol::new(KAD_PROTOCOL));
        kad_cfg.set_record_filtering(kad::StoreInserts::FilterBoth);
        kad_cfg.set_max_packet_size(MAX_KAD_PACKET_SIZE);
        let store_cfg = kad::store::MemoryStoreConfig {
            max_provided_keys: MAX_PROVIDED_KEYS,
            max_records: MAX_DHT_RECORDS,
            max_value_bytes: MAX_FEED_SIZE,
            ..Default::default()
        };
        let store = MemoryStore::with_config(peer_id, store_cfg);
        let kademlia = kad::Behaviour::with_config(peer_id, store, kad_cfg);
        let identify = identify::Behaviour::new(identify::Config::new(
            IDENTIFY_PROTOCOL.to_string(),
            key.public(),
        ));
        // Codec cbor avec des plafonds relevés pour la cible média (segments HLS).
        let block_codec = request_response::cbor::codec::Codec::default()
            .set_request_size_maximum(MAX_BLOCK_REQUEST_SIZE)
            .set_response_size_maximum(MAX_BLOCK_SIZE);
        let blocks = request_response::Behaviour::with_codec(
            block_codec,
            [(StreamProtocol::new(BLOCK_PROTOCOL), ProtocolSupport::Full)],
            request_response::Config::default(),
        );
        // Feeds signés diffusés en gossipsub. Messages signés par l'identité
        // libp2p. `validate_messages` : un message n'est RELAYÉ qu'après que la
        // couche applicative a rapporté son verdict (feed vérifié) — voir
        // `EventLoop::handle_feed_message` ; sans rapport, plus rien ne circule.
        let gossipsub_cfg = gossipsub::ConfigBuilder::default()
            .max_transmit_size(MAX_FEED_SIZE)
            .validate_messages()
            .build()
            .expect("config gossipsub valide");
        let mut gossipsub = gossipsub::Behaviour::new(
            gossipsub::MessageAuthenticity::Signed(key.clone()),
            gossipsub_cfg,
        )
        .expect("config gossipsub valide");
        // Peer scoring : chaque feed invalide rapporté (Reject) dégrade le score
        // de son émetteur ; sous les seuils par défaut, ses messages ne sont
        // plus relayés puis le pair est graylisté. C'est la brique de
        // réputation contre l'inondation du catalogue par des clés jetables.
        let mut score_params = gossipsub::PeerScoreParams::default();
        for topic in [FEEDS_TOPIC, REPORTS_TOPIC] {
            score_params.topics.insert(
                gossipsub::IdentTopic::new(topic).hash(),
                gossipsub::TopicScoreParams::default(),
            );
        }
        gossipsub
            .with_peer_score(score_params, gossipsub::PeerScoreThresholds::default())
            .expect("paramètres de scoring valides");
        let mdns = Toggle::from(if mdns_enabled {
            mdns::tokio::Behaviour::new(mdns::Config::default(), peer_id).ok()
        } else {
            None
        });
        Self {
            kademlia,
            identify,
            ping: ping::Behaviour::default(),
            blocks,
            gossipsub,
            relay_client,
            dcutr: dcutr::Behaviour::new(peer_id),
            mdns,
        }
    }
}

/// Commandes envoyées à la boucle d'évènements.
enum Command {
    Listen {
        addr: Multiaddr,
        tx: oneshot::Sender<CoreResult<Multiaddr>>,
    },
    Dial {
        addr: Multiaddr,
        tx: oneshot::Sender<CoreResult<()>>,
    },
    AddAddress {
        peer: PeerId,
        addr: Multiaddr,
    },
    Provide {
        key: RecordKey,
        tx: oneshot::Sender<CoreResult<()>>,
    },
    GetProviders {
        key: RecordKey,
        tx: oneshot::Sender<HashSet<PeerId>>,
    },
    RequestBlock {
        peer: PeerId,
        cid: Cid,
        tx: oneshot::Sender<CoreResult<Vec<u8>>>,
    },
    ListenAddrs {
        tx: oneshot::Sender<Vec<Multiaddr>>,
    },
    PublishFeed {
        data: Vec<u8>,
        tx: oneshot::Sender<CoreResult<()>>,
    },
    PutRecord {
        key: RecordKey,
        value: Vec<u8>,
        tx: oneshot::Sender<CoreResult<()>>,
    },
    GetRecord {
        key: RecordKey,
        tx: oneshot::Sender<Vec<Vec<u8>>>,
    },
    PeerScore {
        peer: PeerId,
        tx: oneshot::Sender<Option<f64>>,
    },
    PublishReport {
        data: Vec<u8>,
        tx: oneshot::Sender<CoreResult<()>>,
    },
    /// Arrête d'annoncer ce nœud comme fournisseur d'un CID (purge de
    /// modération par clé, tâche d/2 — voir `stop_providing_inner`).
    /// Fire-and-forget : pas de réponse attendue, best-effort comme
    /// `Provide`/`Command::Provide` côté annonce.
    StopProviding {
        key: RecordKey,
    },
    /// Peuple la table de routage Kademlia depuis les pairs déjà connus
    /// (`kademlia.bootstrap()`). `NoKnownPeers` (aucun pair ajouté au
    /// préalable, ex. liste de bootstraps vide) est renvoyé comme `Err` ici
    /// mais n'est pas propagé par [`Node::bootstrap`] (journalisé seulement).
    Bootstrap {
        tx: oneshot::Sender<Result<(), String>>,
    },
    /// Nombre de pairs actuellement connectés (`Swarm::connected_peers`).
    ConnectedPeers {
        tx: oneshot::Sender<usize>,
    },
}

/// Politique de stockage appliquée par [`Node::get_with`] lors d'une
/// récupération réseau (retrait de seed-what-you-consume, spec channels
/// lot c) : un hit local est toujours servi tel quel et le checkpoint
/// modération #2 s'applique dans les deux cas — seul le sort du bloc
/// *nouvellement récupéré depuis le réseau* diffère.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorePolicy {
    /// Ancien comportement : le bloc est mis en cache ET réannoncé (le nœud
    /// devient fournisseur). Réservé aux cas où le nœud choisit explicitement
    /// de seeder ce contenu (channel souscrit, ingestion, réparation d'un
    /// cache local corrompu).
    Seed,
    /// Rien n'est écrit ni annoncé : les octets sont rendus à l'appelant et
    /// oubliés. C'est le nouveau défaut de [`Node::get`] — consommer un
    /// contenu ne doit plus, par défaut, engager le nœud à le seeder.
    Stream,
}

/// Poignée vers un nœud P2P en fonctionnement.
#[derive(Clone)]
pub struct Node {
    peer_id: PeerId,
    keypair: Keypair,
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    catalog: Arc<Mutex<Catalog>>,
    catalog_events: tokio::sync::broadcast::Sender<()>,
    reports: Arc<Mutex<ReportBook>>,
    feed_seq: Arc<Mutex<u64>>,
    channel_profile: Arc<Mutex<ChannelMeta>>,
    /// Abonnements locaux (channels suivis) — état **privé** du nœud, jamais
    /// publié sur le réseau (spec channels §2).
    subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Bootstraps ajoutés par l'utilisateur, persistés `.bootstraps` — les
    /// compilés ([`compiled_bootstraps`]) ne sont PAS stockés ici, seulement
    /// ajoutés à la lecture par [`Node::bootstraps`].
    bootstraps: Arc<Mutex<BTreeSet<Multiaddr>>>,
    /// Index de seed proactif (spec channels lot c) : publications retenues
    /// par émetteur, pins, quota — voir [`crate::seeding`].
    seed_index: Arc<Mutex<SeedIndex>>,
    /// Quota de seed courant (octets), persisté à côté de l'index.
    seed_quota: Arc<Mutex<u64>>,
    /// Notifie chaque publication nouvellement seedée ou purgée (FFI listener
    /// à venir tâche 5).
    seed_events: tokio::sync::broadcast::Sender<()>,
    /// Réveil best-effort de `seed_loop` (ex. changement de quota) — distinct
    /// de `catalog_events` : un changement de quota n'est pas un changement de
    /// catalogue.
    seed_wake: tokio::sync::broadcast::Sender<()>,
    /// Demande d'indexation IMMÉDIATE d'une publication précise
    /// `(émetteur, manifeste)`, adressée à `seed_loop` — distincte de
    /// `seed_wake` (« repasse en revue les abonnements ») : ici l'émetteur
    /// n'est justement PAS souscrit, le round-robin ne le visiterait jamais.
    /// Émise par une session de lecture `Seed` hors abonnement à sa
    /// complétion (spec persistance §3, « seed de ce que je regarde »).
    seed_now: mpsc::Sender<(PeerId, Cid)>,
    /// Réglage « conserver et resservir ce que je regarde » (spec persistance
    /// §3), persisté (dotfile `.seed_watched`), **défaut inactif**.
    /// Contrairement à `mdns_enabled`, l'effet est **immédiat** : il n'est lu
    /// qu'à l'ouverture d'une session (`open_stream`).
    seed_watched: Arc<AtomicBool>,
    /// Channels bloqués LOCALEMENT (tâche 3) : préférence strictement privée
    /// de ce nœud, jamais publiée ni signalée sur le réseau (même patron que
    /// `subscriptions`, dotfile `.blocked_channels`). Fusionné avec les clés
    /// bannies par denylist (`Moderation::is_blocked_key`) pour l'enforcement
    /// aux mêmes checkpoints (voir `is_key_blocked_inner`).
    blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Éditeurs de denylist souscrits (spec 2026-09-06), persistés
    /// `.denylist_issuers`. Contrairement aux abonnements de channel, cet
    /// ensemble contient toujours l'éditeur projet quand il est connu
    /// (`project_issuer`), réinséré à chaque construction.
    denylist_issuers: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Éditeur de la liste de modération PROJET, compilé dans le binaire
    /// (`moderation::project_issuer`). `None` pour les constructeurs
    /// `with_moderation*` (tests et opérateurs qui composent leur propre
    /// modération) ; `Some` pour `Node::new`/`Node::open`, où il est
    /// **non retirable** — c'est le garde-fou non désactivable.
    project_issuer: Option<PeerId>,
    /// Tic « la modération a changé » (liste appliquée plus récente, ou
    /// éditeur retiré) — distinct de `catalog_events` : un front peut vouloir
    /// rafraîchir l'état des listes sans qu'un feed ait bougé.
    moderation_events: tokio::sync::broadcast::Sender<()>,
    /// Marqueur de vivacité : la tâche de suivi périodique n'en tient qu'un
    /// [`Weak`], ce qui lui permet de s'arrêter dès que toutes les poignées
    /// `Node` (qui clonent ce `Arc`) sont tombées, sans jamais retenir un
    /// `Node` fort qui empêcherait la boucle d'évènements de s'arrêter. Jamais
    /// lu directement : seul son compteur de références (via `Clone`) importe.
    #[allow(dead_code)]
    alive: Arc<()>,
    /// Vrai dès que [`Node::listen`] a démarré la boucle de maintenance
    /// ([`maintenance_loop`]). Partagé par toutes les poignées clonées : deux
    /// `listen` (sur deux adresses, ou depuis deux clones) ne doivent démarrer
    /// qu'**une** boucle — sinon chaque appel ajouterait une passe de
    /// réannonce concurrente sur la même DHT.
    maintenance_started: Arc<AtomicBool>,
    /// Intervalle de la boucle de maintenance, fixé au constructeur (voir
    /// [`REPROVIDE_INTERVAL`]).
    reprovide_interval: Duration,
    cmd_tx: mpsc::Sender<Command>,
    /// Backend de repli de récupération froide (ADR 0008, CS-a tâche 3) —
    /// `None` par défaut : aucun câblage de production dans cette tâche, seule
    /// l'injection de test (`with_cold_for_tests`) le peuple. Gaté par la
    /// feature `cold-storage` : absent de la struct (et donc du binaire) dans
    /// un build par défaut.
    #[cfg(feature = "cold-storage")]
    cold: Option<Arc<dyn ColdStore>>,
    /// Débrayage du repli froid, persisté (dotfile `.cold_enabled`) — un
    /// utilisateur peut vouloir désactiver l'appel réseau au froid (coût,
    /// vie privée) sans recompiler. Défaut vrai (absent/corrompu → activé).
    /// Ungaté (tâche CS-b 1, décision A) : le réglage est mémorisé quelle que
    /// soit la feature de build, seul le repli réseau lui-même reste gaté
    /// (`cold`, ci-dessus).
    cold_retrieval_enabled: Arc<AtomicBool>,
    /// Débrayage mDNS (tâche 2), persisté (dotfile `.mdns_enabled`), défaut
    /// actif. Contrairement à `cold_retrieval_enabled`, ce réglage ne prend
    /// effet qu'au **prochain démarrage** (`build_swarm` construit le
    /// comportement `mdns` une fois pour toutes) — voir la doc de
    /// [`Node::set_mdns`].
    mdns_enabled: Arc<AtomicBool>,
    /// Sessions de lecture progressive ouvertes (spec 2026-09-05). Aucune
    /// session ne détient de `Node` (voir `Fetcher`) : lâcher la dernière
    /// poignée lâche la table, donc arrête serveurs et boucles.
    streams: Arc<Mutex<HashMap<u64, StreamSession>>>,
    stream_next_id: Arc<AtomicU64>,
    /// Tic par session (`id`) à chaque changement d'état (listener FFI).
    stream_events: tokio::sync::broadcast::Sender<u64>,
}

/// Ce qu'il faut pour récupérer un bloc (P2P + repli froid) **sans** détenir
/// une poignée `Node` : utilisé par les tâches de fond qui ne doivent pas
/// retenir le nœud en vie (boucle de fetch d'une session de lecture).
#[derive(Clone)]
pub(crate) struct Fetcher {
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    cmd_tx: mpsc::Sender<Command>,
    peer_id: PeerId,
    keypair: Keypair,
    reports: Arc<Mutex<ReportBook>>,
    #[cfg(feature = "cold-storage")]
    cold: Option<Arc<dyn ColdStore>>,
    #[cfg_attr(not(feature = "cold-storage"), allow(dead_code))]
    cold_retrieval_enabled: Arc<AtomicBool>,
}

impl Fetcher {
    /// `root` : indice de racine (annonce par racine, ADR 0012) — pour un
    /// segment, le CID du manifeste qui le liste ; `None` pour un root
    /// (manifeste, bloc nu). Voir [`Node::get_with_root`].
    pub(crate) async fn get_with(
        &self,
        cid: Cid,
        policy: StorePolicy,
        root: Option<Cid>,
    ) -> CoreResult<Vec<u8>> {
        let result = get_with_inner(
            &self.blockstore,
            &self.moderation,
            &self.cmd_tx,
            self.peer_id,
            &self.keypair,
            &self.reports,
            cid,
            policy,
            root,
        )
        .await;
        // Repli de récupération froide (ADR 0008, CS-a tâche 3) : uniquement
        // sur `NoProviders` (plus aucun fournisseur P2P), jamais sur les
        // autres erreurs (`Moderated` en particulier reste un refus ferme).
        // No-op garanti si la feature est absente ou si aucun `ColdStore`
        // n'est câblé : `result` est alors renvoyé tel quel, comportement
        // identique à avant cette tâche.
        #[cfg(feature = "cold-storage")]
        if matches!(&result, Err(CoreError::NoProviders(_)))
            && self.cold_retrieval_enabled.load(Ordering::Relaxed)
        {
            if let Some(cold) = self.cold.as_ref() {
                return cold_fallback_inner(
                    &self.blockstore,
                    &self.moderation,
                    &self.cmd_tx,
                    &self.reports,
                    &self.keypair,
                    cold,
                    cid,
                    policy,
                    root,
                )
                .await;
            }
        }
        result
    }
}

/// Aperçu d'un channel résolu par lien (spec 2026-07-23, partie A), voir
/// [`Node::resolve_channel`]. Instantané en lecture seule — ne crée ni
/// n'implique aucun abonnement.
#[derive(Debug, Clone)]
pub struct ChannelPreview {
    pub issuer: PeerId,
    pub channel: ChannelMeta,
    pub items: Vec<CatalogItem>,
    pub subscribed: bool,
    pub blocked: bool,
}

/// Convertit les entrées d'un [`Feed`] en [`CatalogItem`] — même règle que
/// [`Catalog::entries`] (CID invalide silencieusement ignoré), dupliquée ici
/// car `resolve_channel` doit pouvoir construire un aperçu SANS passer par le
/// catalogue (chemin clé bloquée, voir sa doc).
fn catalog_items_from_feed(feed: &Feed) -> Vec<CatalogItem> {
    feed.entries
        .iter()
        .filter_map(|e| {
            e.cid.parse::<Cid>().ok().map(|cid| CatalogItem {
                cid,
                title: e.title.clone(),
                tags: e.tags.clone(),
                provenance: e.provenance.clone(),
            })
        })
        .collect()
}

impl Node {
    /// Construit un nœud avec un moteur de modération vide, **souscrit à
    /// l'éditeur de la liste projet** compilé dans le binaire
    /// ([`crate::moderation::project_issuer`]) : c'est le garde-fou par défaut,
    /// non désactivable (voir [`Node::unsubscribe_denylist_issuer`]). Le moteur
    /// démarre vide, puis se remplit depuis le cache disque et la DHT.
    ///
    /// Une valeur `deny/project.issuer` invalide fait échouer la construction :
    /// démarrer sans savoir quelle clé fait autorité reviendrait à démarrer
    /// sans garde-fou.
    pub async fn new(keypair: Keypair, blockstore: Blockstore) -> CoreResult<Self> {
        Self::with_moderation_and_intervals(
            keypair,
            blockstore,
            Moderation::new(),
            FOLLOW_INTERVAL,
            SEED_INTERVAL,
            REPROVIDE_INTERVAL,
            Some(crate::moderation::project_issuer()?),
        )
        .await
    }

    /// Ouvre (ou crée) un nœud sous `data_dir` : identité Ed25519 persistée +
    /// magasin de blocs, **souscrit à l'éditeur de la liste projet** comme
    /// [`Node::new`] : les listes déjà en cache sont appliquées avant tout
    /// réseau, puis rafraîchies depuis la DHT. Point d'entrée commun aux
    /// fronts (via FFI) et aux consommateurs Rust directs (GTK).
    pub async fn open(data_dir: &Path) -> CoreResult<Self> {
        let keypair = identity::load_or_generate(data_dir.join("node.key"))?;
        let blockstore = Blockstore::open(data_dir.join("blocks"))?;
        Self::build(
            keypair,
            blockstore,
            Moderation::new(),
            FOLLOW_INTERVAL,
            SEED_INTERVAL,
            REPROVIDE_INTERVAL,
            Some(crate::moderation::project_issuer()?),
            true,
        )
        .await
    }

    /// Comme [`Node::open`], mais mDNS ne démarre que si `.mdns_enabled` dit
    /// explicitement `true` — pour les tests et les outils qui ne doivent ni
    /// révéler leur présence sur le LAN ni composer vers des nœuds étrangers
    /// (voir la revue finale du lot « découverte initiale » : mDNS actif par
    /// défaut dans toute la suite de tests couplait des nœuds sans rapport et
    /// cassait des assertions de comptage exact de fournisseurs).
    #[doc(hidden)]
    pub async fn open_isolated(data_dir: &Path) -> CoreResult<Self> {
        let keypair = identity::load_or_generate(data_dir.join("node.key"))?;
        let blockstore = Blockstore::open(data_dir.join("blocks"))?;
        Self::build(
            keypair,
            blockstore,
            Moderation::new(),
            FOLLOW_INTERVAL,
            SEED_INTERVAL,
            REPROVIDE_INTERVAL,
            Some(crate::moderation::project_issuer()?),
            false,
        )
        .await
    }

    /// Se connecte à un pair désigné par une multiaddr terminée par
    /// `/p2p/<peerid>` : enregistre son adresse dans la table de routage puis
    /// compose. Logique d'orchestration partagée (ne pas dupliquer côté front).
    pub async fn connect(&self, addr: Multiaddr) -> CoreResult<()> {
        let (peer, base) = split_peer_id(addr)?;
        self.add_address(peer, base.clone()).await?;
        self.dial(base).await
    }

    /// Construit un nœud avec un moteur de modération explicite (tests, opérateurs
    /// qui souscrivent à des denylists tierces). Démarre la boucle d'évènements.
    pub async fn with_moderation(
        keypair: Keypair,
        blockstore: Blockstore,
        moderation: Moderation,
    ) -> CoreResult<Self> {
        Self::with_moderation_and_follow_interval(keypair, blockstore, moderation, FOLLOW_INTERVAL)
            .await
    }

    /// Comme [`Node::with_moderation`], mais avec un `follow_interval` de
    /// suivi actif explicite plutôt que la constante de production
    /// [`FOLLOW_INTERVAL`] (5 min, bien trop longue pour un test). Le
    /// `seed_interval` (lot c) reste la constante de production
    /// [`SEED_INTERVAL`] — utiliser [`Node::with_moderation_and_intervals`]
    /// pour le surcharger aussi.
    #[doc(hidden)]
    pub async fn with_moderation_and_follow_interval(
        keypair: Keypair,
        blockstore: Blockstore,
        moderation: Moderation,
        follow_interval: Duration,
    ) -> CoreResult<Self> {
        Self::with_moderation_and_intervals(
            keypair,
            blockstore,
            moderation,
            follow_interval,
            SEED_INTERVAL,
            REPROVIDE_INTERVAL,
            None,
        )
        .await
    }

    /// Comme [`Node::with_moderation`], mais avec `follow_interval` (suivi de
    /// channel), `seed_interval` (seed proactif, lot c) ET
    /// `reprovide_interval` (maintenance réseau) explicites plutôt que les
    /// constantes de production
    /// [`FOLLOW_INTERVAL`]/[`SEED_INTERVAL`]/[`REPROVIDE_INTERVAL`] (bien trop
    /// longues pour un test). Réservé aux tests : contrairement à un setter
    /// post-construction (qui entrerait en course avec la toute première
    /// lecture de l'intervalle par la boucle correspondante — voir le
    /// commentaire sur `FOLLOW_INTERVAL`), les trois intervalles sont
    /// effectifs **avant** le `tokio::spawn` de leur boucle, donc sans course
    /// possible.
    ///
    /// `project_issuer` est l'éditeur de denylist non retirable de ce nœud :
    /// `Some(_)` pour [`Node::new`]/[`Node::open`] (clé projet compilée),
    /// `None` pour les autres constructeurs, qui composent leur modération
    /// eux-mêmes (tests, opérateurs).
    #[doc(hidden)]
    pub async fn with_moderation_and_intervals(
        keypair: Keypair,
        blockstore: Blockstore,
        moderation: Moderation,
        follow_interval: Duration,
        seed_interval: Duration,
        reprovide_interval: Duration,
        project_issuer: Option<PeerId>,
    ) -> CoreResult<Self> {
        Self::build(
            keypair,
            blockstore,
            moderation,
            follow_interval,
            seed_interval,
            reprovide_interval,
            project_issuer,
            false,
        )
        .await
    }

    /// Corps commun de tous les constructeurs. `mdns_default` est la valeur
    /// utilisée quand `.mdns_enabled` est absent/illisible : `true` pour
    /// [`Node::open`] (fronts, CLI — le confort de la découverte locale prime),
    /// `false` pour tout le reste ([`Node::new`], `with_moderation*`, et donc
    /// les démons `champinium-seed`/`champinium-bootstrap` ainsi que toute la
    /// suite de tests) — un nœud ne démarre un socket multicast que si un
    /// dotfile explicite le demande.
    // Corps commun privé de six constructeurs : chaque paramètre y est un
    // réglage que l'un d'eux surcharge (les trois intervalles pour les tests,
    // l'éditeur projet pour `new`/`open`, mDNS pour `open` vs
    // `open_isolated`). Les regrouper dans une struct de config déplacerait le
    // bruit d'un cran sans rien clarifier — la fonction n'est jamais appelée
    // hors de ce bloc `impl`.
    #[allow(clippy::too_many_arguments)]
    async fn build(
        keypair: Keypair,
        blockstore: Blockstore,
        moderation: Moderation,
        follow_interval: Duration,
        seed_interval: Duration,
        reprovide_interval: Duration,
        project_issuer: Option<PeerId>,
        mdns_default: bool,
    ) -> CoreResult<Self> {
        let peer_id = identity::peer_id(&keypair);
        // Débrayage mDNS (tâche 2) : lu AVANT `build_swarm` — contrairement au
        // débrayage de repli froid (simple lecture d'un `bool`), celui-ci
        // conditionne la construction du comportement réseau lui-même, donc
        // aucun setter post-construction ne peut l'appliquer avant le prochain
        // démarrage (même remarque que `FOLLOW_INTERVAL`).
        let mdns_enabled_initial = load_mdns_enabled(&blockstore).unwrap_or(mdns_default);
        let mut swarm = build_swarm(keypair.clone(), mdns_enabled_initial)?;
        // Mode serveur : stocke et sert les provider records (pas seulement client).
        swarm
            .behaviour_mut()
            .kademlia
            .set_mode(Some(kad::Mode::Server));
        // Souscription aux topics des feeds et des signalements.
        let topic = gossipsub::IdentTopic::new(FEEDS_TOPIC);
        let reports_topic = gossipsub::IdentTopic::new(REPORTS_TOPIC);
        for t in [&topic, &reports_topic] {
            swarm
                .behaviour_mut()
                .gossipsub
                .subscribe(t)
                .map_err(|e| CoreError::Network(format!("gossipsub subscribe: {e}")))?;
        }

        let moderation = Arc::new(RwLock::new(moderation));
        let catalog = Arc::new(Mutex::new(Catalog::new()));
        // Abonnements locaux persistés (spec channels §2) : rechargés avant le
        // démarrage de la boucle de suivi pour que le passage initial les couvre.
        let subscriptions = Arc::new(Mutex::new(load_subscriptions(&blockstore)));
        // Bootstraps persistés par l'utilisateur (les compilés ne sont pas
        // stockés ici, voir la doc du champ `Node::bootstraps`).
        let bootstraps = Arc::new(Mutex::new(load_bootstraps(&blockstore)));
        // Channels bloqués localement (tâche 3) : rechargés avant le démarrage
        // de la boucle de gossip (le check d'ingestion catalogue doit en tenir
        // compte dès le premier feed reçu).
        let blocked_channels = Arc::new(Mutex::new(load_blocked_channels(&blockstore)));

        // Éditeurs de denylist souscrits (spec 2026-09-06) : l'éditeur projet
        // est réinséré ici même si le fichier persisté ne le contient pas
        // (fichier absent, effacé à la main, ou écrit par une version
        // antérieure) — c'est ce qui rend le garde-fou non désactivable.
        let mut issuers = load_denylist_issuers(&blockstore);
        if let Some(p) = project_issuer {
            issuers.insert(p);
        }
        // Cache disque AVANT tout réseau : la protection d'hier survit à un
        // démarrage hors ligne, plutôt que de laisser une fenêtre non modérée
        // jusqu'à la première réponse de la DHT. Seules les listes d'un
        // éditeur encore souscrit sont appliquées (un cache orphelin ne doit
        // pas ressusciter une souscription retirée).
        let mut cached_list_applied = false;
        {
            let mut guard = moderation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for list in crate::moderation::load_cached_lists(blockstore.root()) {
                match list.issuer_peer_id() {
                    Ok(issuer) if issuers.contains(&issuer) => match guard.apply_list(&list) {
                        Ok(_) => cached_list_applied = true,
                        Err(e) => {
                            tracing::warn!("denylist en cache ignorée ({issuer}): {e}")
                        }
                    },
                    _ => {}
                }
            }
        }
        // Livre de signalements construit APRÈS les éditeurs souscrits : ses
        // clés de confiance sont exactement cet ensemble (éditeur projet
        // compris), sinon le premier rapport reçu d'un éditeur souscrit
        // tomberait à l'étage « autres » jusqu'au prochain `retrust`.
        let reports = Arc::new(Mutex::new(ReportBook::with_trusted(
            issuers.iter().copied().collect(),
        )));
        let denylist_issuers = Arc::new(Mutex::new(issuers));
        let (moderation_events, _) = tokio::sync::broadcast::channel(64);

        // Canal d'événements « catalogue mis à jour » : capacité large car un
        // abonné lent ne doit pas perdre le signal (les tics sont fusionnables :
        // rater un tic mais en recevoir un plus tard suffit à se resynchroniser).
        let (catalog_events, _) = tokio::sync::broadcast::channel(64);
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let event_loop = EventLoop::new(
            swarm,
            blockstore.clone(),
            moderation.clone(),
            catalog.clone(),
            catalog_events.clone(),
            reports.clone(),
            subscriptions.clone(),
            blocked_channels.clone(),
            topic,
            reports_topic,
            cmd_rx,
        );
        tokio::spawn(event_loop.run());

        // Reprend le seq de feed là où il s'était arrêté (sinon un nœud redémarré
        // republierait un seq plus petit, ignoré par le LWW des catalogues pairs).
        // The matching feed goes back into the catalogue, before the startup purge below so
        // that a ban on this node's own key applies to it like to any other issuer.
        let (last_seq, own_feed) = own_feed::load(blockstore.root(), &peer_id);
        let feed_seq = Arc::new(Mutex::new(last_seq));
        if let Some(feed) = own_feed {
            catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .apply(feed, &HashSet::new())?;
        }
        let own_key_blocked = is_key_blocked_inner(&moderation, &blocked_channels, &peer_id);
        // Recharge le profil de channel persisté (identité éditoriale, spec
        // channels §1) : un profil corrompu ne doit pas empêcher le démarrage.
        let channel_profile = Arc::new(Mutex::new(load_channel_profile(&blockstore)));

        // Index de seed proactif (lot c) : rechargé depuis le disque (défaut
        // vide/quota par défaut si absent — un index/quota corrompu ne doit
        // pas empêcher le démarrage, même logique que le profil de channel).
        let seed_index = Arc::new(Mutex::new(seeding::load_seed_index(&blockstore)));
        let seed_quota = Arc::new(Mutex::new(seeding::load_seed_quota(&blockstore)));
        let (seed_events, _) = tokio::sync::broadcast::channel(64);
        let (seed_wake, _) = tokio::sync::broadcast::channel(16);
        // Demandes d'indexation immédiate (sessions `Seed` hors abonnement).
        // Canal borné et jamais attendu (`try_send` côté session) : saturer
        // ne bloque jamais une lecture, au pire une publication regardée
        // n'entre pas à l'index — dégradation acceptable pour un opt-in.
        let (seed_now, seed_now_rx) = mpsc::channel(64);
        // Défaut `false` : retenir hors abonnement consomme le quota.
        let seed_watched = Arc::new(AtomicBool::new(load_seed_watched(&blockstore)));

        let alive = Arc::new(());

        let moderation_state = ModerationState {
            cmd_tx: cmd_tx.clone(),
            blockstore: blockstore.clone(),
            moderation: moderation.clone(),
            catalog: catalog.clone(),
            catalog_events: catalog_events.clone(),
            seed_index: seed_index.clone(),
            seed_events: seed_events.clone(),
            blocked_channels: blocked_channels.clone(),
            denylist_issuers: denylist_issuers.clone(),
            moderation_events: moderation_events.clone(),
        };
        // A cached list purges like a list that has just arrived: the previous run may have
        // stopped between the ban and its purge, and a list already known is `Stale` when it is
        // fetched again, so nothing else would purge it. Done before the node is returned (hence
        // before any `listen`) and before the seed loop starts, so the banned stock is never
        // served. A failure must not prevent the node from starting. The purge also removes this
        // node's own feed, just loaded, when its key is blocked by a local block alone.
        if cached_list_applied || own_key_blocked {
            match purge_after_denylist_inner(&moderation_state).await {
                Ok(0) => {}
                Ok(n) => tracing::info!("startup: {n} blocks purged by the cached denylists"),
                Err(e) => tracing::warn!("startup purge failed: {e}"),
            }
        }

        // Suivi actif périodique des channels souscrits (spec channels §2) : ne
        // tient qu'un `Weak<()>` — dès que la dernière poignée `Node` tombe,
        // `alive_weak.upgrade()` échoue et la boucle s'arrête, libérant son
        // clone de `cmd_tx` (sinon la boucle d'évènements ne s'arrêterait
        // jamais : `cmd_rx.recv()` ne renvoie `None` que quand tous les
        // émetteurs sont tombés). `follow_interval` est fixé une fois pour
        // toutes ici, avant ce spawn — voir le commentaire sur
        // [`FOLLOW_INTERVAL`] pour la course que ça évite.
        tokio::spawn(follow_loop(
            Arc::downgrade(&alive),
            moderation_state,
            subscriptions.clone(),
            follow_interval,
        ));

        // Seed proactif des channels souscrits (lot c) : même patron de
        // vivacité que `follow_loop` (Weak, jamais un `Node` fort). Se
        // réveille aussi sur `catalog_events` (nouvelle publication à seeder
        // au plus vite) et sur `seed_wake` (ex. changement de quota).
        tokio::spawn(seed_loop(
            Arc::downgrade(&alive),
            SeedLoopState {
                cmd_tx: cmd_tx.clone(),
                blockstore: blockstore.clone(),
                moderation: moderation.clone(),
                catalog: catalog.clone(),
                subscriptions: subscriptions.clone(),
                blocked_channels: blocked_channels.clone(),
                seed_index: seed_index.clone(),
                seed_quota: seed_quota.clone(),
                seed_events: seed_events.clone(),
                reports: reports.clone(),
                keypair: keypair.clone(),
                peer_id,
                quota_blocked: Arc::new(Mutex::new(HashSet::new())),
            },
            catalog_events.subscribe(),
            seed_wake.subscribe(),
            seed_now_rx,
            seed_interval,
        ));

        // Repli froid (CS-a tâche 3) : recharge le débrayage persisté (défaut
        // activé si absent/corrompu, même patron que le profil de channel ou
        // l'index de seed — un dotfile illisible ne doit jamais empêcher le
        // démarrage du nœud). Aucun backend réel câblé ici : `cold` reste
        // `None` tant qu'aucun appelant n'utilise `with_cold_for_tests`. Le
        // débrayage lui-même est ungaté (tâche CS-b 1) : le réglage se lit/
        // s'écrit même dans un build par défaut, sans effet réseau sans la
        // feature.
        let cold_retrieval_enabled = Arc::new(AtomicBool::new(load_cold_enabled(&blockstore)));
        let mdns_enabled = Arc::new(AtomicBool::new(mdns_enabled_initial));

        // Purge des sessions de lecture orphelines (un front qui n'a pas fermé).
        let _ = std::fs::remove_dir_all(stream::streams_root(&blockstore));
        let (stream_events, _) = tokio::sync::broadcast::channel(64);

        Ok(Self {
            peer_id,
            keypair,
            blockstore,
            moderation,
            catalog,
            catalog_events,
            reports,
            feed_seq,
            channel_profile,
            subscriptions,
            bootstraps,
            seed_index,
            seed_quota,
            seed_events,
            seed_wake,
            seed_now,
            seed_watched,
            blocked_channels,
            denylist_issuers,
            project_issuer,
            moderation_events,
            alive,
            maintenance_started: Arc::new(AtomicBool::new(false)),
            reprovide_interval,
            cmd_tx,
            #[cfg(feature = "cold-storage")]
            cold: None,
            cold_retrieval_enabled,
            mdns_enabled,
            streams: Arc::new(Mutex::new(HashMap::new())),
            stream_next_id: Arc::new(AtomicU64::new(0)),
            stream_events,
        })
    }

    /// Rapporteurs **distincts** ayant signalé ce CID (agrégat local, borné),
    /// séparés en rapporteurs **de confiance** (éditeurs de denylist souscrits)
    /// et autres. Matière première pour un éditeur de denylist — aucun effet
    /// automatique sur le contenu. Seule la colonne « de confiance » résiste
    /// aux identités jetables.
    pub fn report_count(&self, cid: &Cid) -> ReportTally {
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tally(cid)
    }

    /// CIDs signalés avec leur tally de rapporteurs distincts par étage.
    pub fn report_counts(&self) -> Vec<(Cid, ReportTally)> {
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tallies()
    }

    /// Signalements agrégés **par émetteur** (spec channels lot d, tâche 4) :
    /// jointure locale entre l'agrégat de rapports existant
    /// ([`Node::report_counts`]) et le mapping CID→émetteur du catalogue
    /// reconstruit localement. Pour chaque émetteur retenu :
    /// `(tally cumulé sur tous ses CIDs signalés — somme des rapporteurs de
    /// confiance et somme des autres —, nombre de CIDs distincts signalés qui
    /// lui sont attribués)`.
    ///
    /// Le cumul additionne des rapporteurs par CID : un même rapporteur
    /// signalant deux CIDs du même émetteur compte deux fois (c'est un volume
    /// de signalements, pas un nombre de personnes).
    ///
    /// **Limites assumées** (deux, de même nature : lister un CID dans un feed
    /// signé ne prouve RIEN sur sa propriété — c'est l'invariant anti-censure
    /// du lot (d) / ADR 0011, qui a justifié de ne dériver aucune liste de
    /// CIDs des feeds côté modération) :
    /// - un CID signalé qui n'apparaît dans AUCUNE entrée du catalogue local
    ///   (émetteur pas vu par ce nœud, ou entrée expirée) n'est PAS attribué ;
    /// - un CID **revendiqué par plusieurs émetteurs** n'est attribué à
    ///   AUCUN d'eux. Il n'existe aucun moyen honnête de désigner un gagnant :
    ///   en choisir un arbitrairement (au hasard de l'itération) permettrait à
    ///   un publieur hostile de **voler** les signalements d'un tiers en
    ///   listant ses CIDs dans son propre feed — et donc de **blanchir** un
    ///   channel réellement problématique au moment précis où la colonne
    ///   `trusted` sert à décider d'un `key_entries`.
    ///
    /// Dans les deux cas le CID reste compté côté [`Node::report_counts`]
    /// (agrégat global, sans attribution). Lecture seule, aucun effet réseau.
    pub fn report_counts_by_channel(&self) -> Vec<(PeerId, ReportTally, u64)> {
        // Tous les revendiquants de chaque CID, pas un seul : voir la limite
        // « CID contesté » ci-dessus.
        let mut claimants: HashMap<Cid, Vec<PeerId>> = HashMap::new();
        for entry in self.catalog_entries() {
            for cid in entry.cids {
                let issuers = claimants.entry(cid).or_default();
                if !issuers.contains(&entry.issuer) {
                    issuers.push(entry.issuer);
                }
            }
        }

        let mut by_channel: HashMap<PeerId, (ReportTally, u64)> = HashMap::new();
        for (cid, reporters) in self.report_counts() {
            // Un seul revendiquant → attribution ; zéro (hors catalogue) ou
            // plusieurs (contesté) → non attribué.
            let Some([issuer]) = claimants.get(&cid).map(Vec::as_slice) else {
                continue;
            };
            let entry = by_channel.entry(*issuer).or_default();
            entry.0.trusted += reporters.trusted;
            entry.0.others += reporters.others;
            entry.1 += 1;
        }
        by_channel
            .into_iter()
            .map(|(issuer, (tally, cids))| (issuer, tally, cids))
            .collect()
    }

    /// Score gossipsub d'un pair (réputation ; `None` si le pair est inconnu
    /// de la couche gossip). Diagnostic/observabilité — les seuils d'application
    /// (arrêt du relais, graylist) sont gérés par gossipsub lui-même.
    pub async fn gossip_peer_score(&self, peer: PeerId) -> CoreResult<Option<f64>> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::PeerScore { peer, tx }).await?;
        rx.await.map_err(|_| CoreError::Shutdown)
    }

    /// S'abonne aux mises à jour du catalogue : un tic est émis à chaque
    /// changement effectif (feed gossip appliqué, publication locale, feed DHT).
    /// Les tics sont fusionnables : un abonné qui prend du retard peut en
    /// manquer, un tic ultérieur suffit à relire l'instantané (`catalog_entries`).
    pub fn subscribe_catalog(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.catalog_events.subscribe()
    }

    /// S'abonne aux évènements de seed proactif (lot c) : un tic est émis à
    /// chaque publication nouvellement seedée ou purgée (désabonnement). Le
    /// listener FFI viendra en tâche 5 ; ce canal est le point d'accroche.
    pub fn subscribe_seed(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.seed_events.subscribe()
    }

    /// `PeerId` du nœud.
    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    /// Accès au magasin de blocs local.
    pub fn blockstore(&self) -> &Blockstore {
        &self.blockstore
    }

    /// Écoute sur `addr` ; renvoie l'adresse effectivement liée.
    ///
    /// Premier `listen` réussi = démarrage de la **maintenance réseau** du
    /// nœud ([`maintenance_loop`] : réannonce des racines + republication des
    /// feeds connus, toutes les [`REPROVIDE_INTERVAL`], première passe en
    /// rattrapage de démarrage dès qu'un premier pair est connecté —
    /// bootstrap, mDNS ou connexion manuelle). C'est ici et pas à la
    /// construction : annoncer des racines depuis un nœud qui n'écoute sur
    /// rien enverrait les pairs vers une adresse injoignable. Une seule boucle
    /// quels que soient le nombre d'appels et de poignées clonées
    /// (`maintenance_started`).
    pub async fn listen(&self, addr: Multiaddr) -> CoreResult<Multiaddr> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::Listen { addr, tx }).await?;
        let bound = rx.await.map_err(|_| CoreError::Shutdown)??;
        if !self.maintenance_started.swap(true, Ordering::SeqCst) {
            tokio::spawn(maintenance_loop(
                Arc::downgrade(&self.alive),
                self.maintenance_state(),
                self.reprovide_interval,
            ));
        }
        Ok(bound)
    }

    /// Vrai si la boucle de maintenance a été démarrée (par un [`Node::listen`]
    /// réussi). Réservé aux tests : sert à vérifier qu'un nœud qui n'écoute pas
    /// n'a aucun effet réseau implicite.
    #[doc(hidden)]
    pub fn maintenance_started_for_tests(&self) -> bool {
        self.maintenance_started.load(Ordering::SeqCst)
    }

    /// Fabrique l'état isolé de la boucle de maintenance (des `Arc` clonés,
    /// jamais un `Node` — voir le commentaire sur [`Node::alive`]).
    fn maintenance_state(&self) -> MaintenanceState {
        MaintenanceState {
            cmd_tx: self.cmd_tx.clone(),
            blockstore: self.blockstore.clone(),
            moderation: self.moderation.clone(),
            catalog: self.catalog.clone(),
            subscriptions: self.subscriptions.clone(),
            seed_index: self.seed_index.clone(),
            blocked_channels: self.blocked_channels.clone(),
            denylist_issuers: self.denylist_issuers.clone(),
            peer_id: self.peer_id,
        }
    }

    /// Adresses d'écoute actuelles.
    pub async fn listen_addrs(&self) -> CoreResult<Vec<Multiaddr>> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::ListenAddrs { tx }).await?;
        rx.await.map_err(|_| CoreError::Shutdown)
    }

    /// Compose vers un pair.
    pub async fn dial(&self, addr: Multiaddr) -> CoreResult<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::Dial { addr, tx }).await?;
        rx.await.map_err(|_| CoreError::Shutdown)?
    }

    /// Enregistre une adresse connue pour un pair (table de routage Kademlia).
    pub async fn add_address(&self, peer: PeerId, addr: Multiaddr) -> CoreResult<()> {
        self.send(Command::AddAddress { peer, addr }).await
    }

    /// Bootstraps connus : compilés ([`compiled_bootstraps`]) ∪ persistés par
    /// l'utilisateur, dédupliqués et triés par chaîne (`BTreeSet<Multiaddr>`).
    pub fn bootstraps(&self) -> Vec<Multiaddr> {
        let mut all: BTreeSet<Multiaddr> = compiled_bootstraps().into_iter().collect();
        all.extend(
            self.bootstraps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned(),
        );
        all.into_iter().collect()
    }

    /// Ajoute un bootstrap connu de l'utilisateur (persisté `.bootstraps`) :
    /// `addr` doit porter un composant `/p2p/<peerid>`, sinon
    /// `CoreError::Network`. Borné à [`MAX_BOOTSTRAPS`] (compilés + persistés
    /// confondus, sur l'union **dédupliquée** que renvoie [`Node::bootstraps`]
    /// — une adresse déjà compilée ou déjà persistée est acceptée de façon
    /// idempotente sans consommer de marge) — anti-DoS, même patron que les
    /// autres ensembles persistés (abonnements, éditeurs de denylist).
    pub async fn add_bootstrap(&self, addr: Multiaddr) -> CoreResult<()> {
        let (peer, base) = split_peer_id(addr.clone())?;
        let already_known = self.bootstraps().contains(&addr);
        if !already_known && self.bootstraps().len() >= MAX_BOOTSTRAPS {
            return Err(CoreError::Network(format!(
                "au plus {MAX_BOOTSTRAPS} bootstraps"
            )));
        }
        {
            let mut set = self
                .bootstraps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            set.insert(addr);
            save_bootstraps(&self.blockstore, &set)?;
        }
        self.add_address(peer, base).await
    }

    /// Compose vers tous les bootstraps connus (best-effort) puis peuple la
    /// table de routage (`kademlia.bootstrap()`). Renvoie le nombre de
    /// bootstraps dont le dial a été accepté. Aucun effet si la liste est
    /// vide (`kademlia.bootstrap()` renvoie alors `NoKnownPeers`, journalisé
    /// mais pas propagé).
    pub async fn bootstrap(&self) -> CoreResult<usize> {
        let mut joined = 0usize;
        for addr in self.bootstraps() {
            if let Ok((peer, _)) = split_peer_id(addr.clone()) {
                if peer == self.peer_id {
                    tracing::debug!("bootstrap {addr} ignoré : c'est ce nœud lui-même");
                    continue;
                }
            }
            match self.connect(addr.clone()).await {
                Ok(()) => joined += 1,
                Err(e) => tracing::warn!("bootstrap {addr} injoignable: {e}"),
            }
        }
        let (tx, rx) = oneshot::channel();
        self.send(Command::Bootstrap { tx }).await?;
        if let Err(e) = rx.await.map_err(|_| CoreError::Shutdown)? {
            // NoKnownPeers quand la liste est vide : pas une erreur applicative.
            tracing::debug!("kademlia.bootstrap: {e}");
        }
        Ok(joined)
    }

    /// Nombre de pairs actuellement connectés.
    pub async fn connected_peers(&self) -> CoreResult<usize> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::ConnectedPeers { tx }).await?;
        rx.await.map_err(|_| CoreError::Shutdown)
    }

    /// Indique si un CID est actuellement bloqué par la modération.
    pub fn is_blocked(&self, cid: &Cid) -> bool {
        self.moderation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_blocked(cid)
    }

    /// Nombre de CIDs actuellement bloqués.
    pub fn blocked_count(&self) -> usize {
        self.moderation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Souscrit **à chaud** à une denylist signée : vérifie la signature, ajoute
    /// ses CIDs ET ses clés au moteur, puis **purge rétroactivement** :
    /// - tout bloc du magasin dont le CID est directement listé (comportement
    ///   historique, denylist v1/v2 par CID) ;
    /// - tout émetteur dont la clé est désormais bannie (v2, finding M2) :
    ///   son entrée de catalogue, ses publications retenues (SeedIndex —
    ///   modération prime sur les pins, `keep_pinned=false`) et leurs blocs
    ///   sont purgés, et le nœud arrête d'en annoncer chacun comme
    ///   fournisseur (`stop_providing_inner`).
    ///
    /// Renvoie le nombre total de blocs supprimés du magasin.
    ///
    /// Chemin **manuel** (liste signée déjà en main) : aucun réseau. Inscrit
    /// aussi son éditeur dans `.denylist_issuers` (finding I2, revue finale
    /// 2026-09-06) — sans quoi cette entrée serait un **orphelin** que ni la
    /// republication ni le rechargement au démarrage ne regardent (même
    /// raisonnement que le garde `subscribed` de `fetch_denylist_inner`),
    /// alors que la purge de blocs, elle, est irréversible. Utilisé par les
    /// tests et les opérateurs qui ont déjà une liste signée en main ; le
    /// chemin réseau ([`Node::fetch_denylist`]) applique exactement la même
    /// purge, via la même fonction libre.
    pub async fn subscribe_denylist(&self, list: &Denylist) -> CoreResult<usize> {
        let issuer = list.issuer_peer_id()?;
        let state = self.moderation_state();
        let applied = {
            let mut mod_guard = self
                .moderation
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            mod_guard.apply_list(list)?
        };
        let saved = {
            let mut issuers = self
                .denylist_issuers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            issuers.insert(issuer);
            save_denylist_issuers(&self.blockstore, &issuers)
        };
        // Ce chemin souscrit lui aussi à l'éditeur : même reclassement que
        // `subscribe_denylist_issuer`. Reclassement AVANT de propager une
        // éventuelle erreur d'écriture : l'ensemble en mémoire a déjà changé,
        // le livre ne doit jamais rester désaccordé de lui.
        self.retrust_reports();
        saved?;
        // La purge reste inconditionnelle (comportement historique : elle
        // rattrape aussi les blocages posés par une souscription antérieure
        // dont le catalogue vient d'être peuplé), mais cache et tic ne sont
        // dus qu'à un changement réel.
        let purged = purge_after_denylist_inner(&state).await?;
        if !matches!(applied, Applied::Stale) {
            if let Err(e) = crate::moderation::save_cached_list(self.blockstore.root(), list) {
                tracing::warn!("mise en cache de la denylist échouée: {e}");
            }
        }
        // Tic inconditionnel : la liste des éditeurs suivis a changé même si
        // le contenu appliqué était périmé.
        let _ = self.moderation_events.send(());
        Ok(purged)
    }

    /// Rassemble les `Arc` de modération dans un [`ModerationState`] — jamais
    /// un `Node` cloné, cf. sa doc.
    fn moderation_state(&self) -> ModerationState {
        ModerationState {
            cmd_tx: self.cmd_tx.clone(),
            blockstore: self.blockstore.clone(),
            moderation: self.moderation.clone(),
            catalog: self.catalog.clone(),
            catalog_events: self.catalog_events.clone(),
            seed_index: self.seed_index.clone(),
            seed_events: self.seed_events.clone(),
            blocked_channels: self.blocked_channels.clone(),
            denylist_issuers: self.denylist_issuers.clone(),
            moderation_events: self.moderation_events.clone(),
        }
    }

    /// Publie une denylist signée dans la DHT sous `/champinium/denylist/
    /// <peerid de l'éditeur>` (outil d'éditeur — spec 2026-09-06). La
    /// signature est vérifiée avant l'envoi : publier une liste qu'on ne peut
    /// pas valider soi-même serait au mieux inutile (les stockeurs la
    /// refuseraient, cf. `is_valid_denylist_record`). Best-effort comme
    /// `publish_feed_with` : le PUT est envoyé à la boucle réseau, pas attendu.
    pub async fn publish_denylist(&self, list: &Denylist) -> CoreResult<()> {
        list.verify()?;
        let issuer = list.issuer_peer_id()?;
        let value = serde_json::to_vec(list)
            .map_err(|e| CoreError::Moderation(format!("json denylist: {e}")))?;
        if value.len() > crate::moderation::MAX_DENYLIST_SIZE {
            return Err(CoreError::Moderation("denylist trop volumineuse".into()));
        }
        let (tx, _rx) = oneshot::channel();
        self.send(Command::PutRecord {
            key: denylist_record_key(&issuer),
            value,
            tx,
        })
        .await
    }

    /// Récupère la denylist d'un éditeur depuis la DHT et la vérifie
    /// (signature + correspondance clé/émetteur).
    ///
    /// Elle n'est **appliquée que si l'éditeur est souscrit** : mise en cache
    /// disque, purge rétroactive et tic de modération, et seulement si son
    /// `seq` est plus récent que celui déjà connu. Pour un éditeur non
    /// souscrit, la liste vérifiée est renvoyée sans aucun effet — c'est ce qui
    /// permet de la prévisualiser avant de décider de suivre l'éditeur, sans
    /// subir une purge de blocs irréversible dont l'effet en mémoire
    /// disparaîtrait au prochain démarrage. Une liste périmée (rejeu d'une
    /// version plus permissive) est renvoyée telle quelle, sans effet non plus.
    pub async fn fetch_denylist(&self, issuer: PeerId) -> CoreResult<Option<Denylist>> {
        fetch_denylist_inner(&self.moderation_state(), issuer).await
    }

    /// Souscrit à un **éditeur** de denylist : persiste immédiatement
    /// (`.denylist_issuers`) puis déclenche un `fetch_denylist` best-effort en
    /// tâche de fond — la boucle de suivi prendra le relais si ce coup d'essai
    /// échoue. Souscrire, c'est suivre la clé : les mises à jour ultérieures
    /// de sa liste sont appliquées automatiquement, sans nouvelle release.
    pub fn subscribe_denylist_issuer(&self, issuer: PeerId) -> CoreResult<()> {
        let saved = {
            let mut issuers = self
                .denylist_issuers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            issuers.insert(issuer);
            save_denylist_issuers(&self.blockstore, &issuers)
        };
        // Cette clé devient une clé de confiance : ses signalements déjà reçus
        // remontent à l'étage « de confiance ». Reclassement AVANT de propager
        // une éventuelle erreur d'écriture : l'ensemble en mémoire a déjà
        // changé, le livre ne doit jamais rester désaccordé de lui.
        self.retrust_reports();
        saved?;
        // La liste des éditeurs a changé : un front qui affiche « mes listes »
        // doit se rafraîchir tout de suite, sans attendre la première liste
        // effectivement récupérée (qui émettra son propre tic).
        let _ = self.moderation_events.send(());
        let state = self.moderation_state();
        tokio::spawn(async move {
            if let Err(e) = fetch_denylist_inner(&state, issuer).await {
                tracing::debug!("fetch immédiat de la denylist de {issuer} échoué: {e}");
            }
        });
        Ok(())
    }

    /// Se désabonne d'un éditeur de denylist : retire ses entrées du moteur
    /// (les CIDs/clés encore portés par un AUTRE éditeur restent bloqués, cf.
    /// [`Moderation::remove_issuer`]), supprime sa liste du cache disque et
    /// émet le tic de modération.
    ///
    /// **L'éditeur projet ne peut pas être retiré** : la denylist par défaut
    /// est un garde-fou non désactivable (AGENTS.md, ADR 0011). La demande est
    /// refusée par `CoreError::Moderation` — un refus de format/politique, pas
    /// un refus de contenu (qui serait `Moderated`).
    pub async fn unsubscribe_denylist_issuer(&self, issuer: PeerId) -> CoreResult<()> {
        if self.project_issuer == Some(issuer) {
            return Err(CoreError::Moderation(
                "l'éditeur projet ne peut pas être retiré".into(),
            ));
        }
        let saved = {
            let mut issuers = self
                .denylist_issuers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            issuers.remove(&issuer);
            save_denylist_issuers(&self.blockstore, &issuers)
        };
        // Cette clé n'est plus de confiance : ses signalements redescendent à
        // l'étage « autres » (sous les bornes de cet étage). Reclassement
        // AVANT de propager une éventuelle erreur d'écriture : l'ensemble en
        // mémoire a déjà changé, le livre ne doit jamais rester désaccordé.
        self.retrust_reports();
        saved?;
        crate::moderation::remove_cached_list(self.blockstore.root(), &issuer);
        self.moderation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_issuer(&issuer);
        // Tic inconditionnel : même si aucune liste de cet éditeur n'avait
        // encore été récupérée (donc `remove_issuer` sans effet), la liste des
        // éditeurs suivis a changé et les fronts l'affichent.
        let _ = self.moderation_events.send(());
        Ok(())
    }

    /// Reclasse les rapporteurs déjà agrégés après un changement de la liste
    /// des éditeurs souscrits : les clés de confiance du livre de signalements
    /// sont exactement les éditeurs souscrits. Purement local, aucun réseau,
    /// et le verrou des rapports n'est jamais tenu à travers un `await`.
    fn retrust_reports(&self) {
        let keys: HashSet<PeerId> = self.denylist_issuers().into_iter().collect();
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retrust(&keys);
    }

    /// Éditeurs de denylist souscrits, **projet d'abord** puis triés
    /// (stabilité d'affichage : la liste non retirable est en tête).
    pub fn denylist_issuers(&self) -> Vec<PeerId> {
        let issuers = self
            .denylist_issuers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: Vec<PeerId> = Vec::with_capacity(issuers.len());
        if let Some(p) = self.project_issuer {
            if issuers.contains(&p) {
                out.push(p);
            }
        }
        out.extend(
            issuers
                .iter()
                .copied()
                .filter(|i| Some(*i) != self.project_issuer),
        );
        out
    }

    /// Éditeur de la liste projet, s'il y en a un (`None` pour les
    /// constructeurs `with_moderation*`).
    pub fn project_issuer(&self) -> Option<PeerId> {
        self.project_issuer
    }

    /// Instantané des entrées connues pour un éditeur souscrit (nom, `seq`,
    /// compteurs) — `None` si aucune liste de cet éditeur n'a encore été
    /// appliquée.
    pub fn denylist_source(&self, issuer: &PeerId) -> Option<crate::moderation::DenylistSource> {
        self.moderation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source(issuer)
    }

    /// Tic à chaque changement effectif de modération (liste plus récente
    /// appliquée, éditeur retiré) — pendant de [`Node::subscribe_catalog`].
    pub fn subscribe_moderation(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.moderation_events.subscribe()
    }

    /// Vrai si tout contenu de cette clé est refusé : par **denylist**
    /// souscrite OU par **blocage local** de channel — la même union que celle
    /// appliquée aux checkpoints (`is_key_blocked_inner`).
    pub fn is_key_blocked(&self, peer: &PeerId) -> bool {
        is_key_blocked_inner(&self.moderation, &self.blocked_channels, peer)
    }

    /// Purge toutes les traces locales ATTRIBUÉES à un émetteur devenu bloqué
    /// (denylist, tâche 2 ; ou blocage local de channel, tâche 3) : retire son
    /// entrée du catalogue, purge le SeedIndex de ses publications
    /// (`keep_pinned=false` : la modération prime sur les pins, contrairement
    /// à `unsubscribe` qui les préserve), supprime du magasin tout bloc
    /// devenu orphelin, puis arrête d'en annoncer chacun comme fournisseur.
    ///
    /// Ne purge QUE ce que ce nœud a lui-même attribué à cet émetteur (son
    /// entrée de catalogue au moment de l'appel + ce que son SeedIndex avait
    /// retenu en son nom) — jamais un contenu tiers découvert en le
    /// mentionnant (revue post-implémentation, finding critique I2 : une clé
    /// bannie ne doit pas pouvoir faire disparaître le contenu d'autrui en le
    /// listant dans son propre feed, ce serait de la censure par injection).
    ///
    /// GUARD (finding I1) : un bloc encore référencé par la publication d'un
    /// AUTRE émetteur (segment partagé, cf. lot c) survit — la suppression
    /// passe par [`remove_unshared_blocks`], la même garde que `unsubscribe`.
    /// Renvoie le nombre de blocs effectivement supprimés du magasin.
    ///
    /// Corps extrait en fonction libre ([`purge_blocked_issuer_inner`]) pour
    /// que la boucle de suivi des denylists puisse purger sans détenir un
    /// `Node` (qui empêcherait l'arrêt de la boucle d'évènements).
    async fn purge_blocked_issuer(&self, issuer: PeerId, entry_cids: &[Cid]) -> usize {
        purge_blocked_issuer_inner(&self.moderation_state(), issuer, entry_cids).await
    }

    /// Publie un feed signé listant `cids` (sans métadonnées) : voir
    /// [`Node::publish_feed_with`].
    pub async fn publish_feed(&self, cids: &[Cid]) -> CoreResult<()> {
        let entries: Vec<FeedEntry> = cids
            .iter()
            .map(|c| FeedEntry::undeclared(c.to_string(), String::new(), Vec::new()))
            .collect();
        self.publish_feed_with(&entries).await
    }

    /// Publie un feed v2 signé avec métadonnées (titre, tags) : l'ajoute au
    /// catalogue local, le diffuse en gossipsub, le PUT dans la DHT, et
    /// **s'annonce fournisseur de chaque tag et de chaque outil déclaré**
    /// (`/champinium/tag/<tag>`) pour la découverte hors gossip. Le `seq` est
    /// incrémenté à chaque appel.
    pub async fn publish_feed_with(&self, entries: &[FeedEntry]) -> CoreResult<()> {
        let profile = self.channel_profile();
        let subs = self.subscriptions_snapshot();
        // Signed, saved and applied under one lock, so that two concurrent publications can
        // neither share a seq nor be saved out of order. The feed is saved before anything is
        // sent: a publication that cannot be remembered is refused, otherwise its declarations
        // would be lost at the next restart. It is verified first, so that a feed out of bounds
        // cannot replace the last good one.
        let (feed, changed) = {
            let mut last_seq = self
                .feed_seq
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The catalogue can be ahead if this identity also published from elsewhere. Its lock
            // is not held during the disk write: the network loop needs it.
            let known = self
                .catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .feed_for(&self.peer_id)
                .map_or(0, |f| f.seq);
            let seq = known.max(*last_seq) + 1;
            let feed = Feed::build_signed_with(&self.keypair, seq, &profile, entries)?;
            feed.verify()?;
            own_feed::save(self.blockstore.root(), &feed)?;
            *last_seq = seq;
            // Le créateur figure dans son propre catalogue.
            let changed = self
                .catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .apply(feed.clone(), &subs)?;
            (feed, changed)
        };
        if changed {
            let _ = self.catalog_events.send(());
        }
        let data = feed.to_json()?.into_bytes();
        // PUT du feed dans la DHT (best-effort) : permet la découverte hors gossip.
        let (put_tx, _put_rx) = oneshot::channel();
        let _ = self
            .cmd_tx
            .send(Command::PutRecord {
                key: feed_record_key(&self.peer_id),
                value: data.clone(),
                tx: put_tx,
            })
            .await;
        // Annonce des tags ET des outils déclarés (best-effort, plafonné) : un
        // outil est une clé de découverte comme un tag, sous le même préfixe.
        // Le fournisseur est l'émetteur lui-même ; un chercheur récupère
        // ensuite son feed SIGNÉ et filtre — une clé annoncée à tort ne fait
        // perdre qu'une requête.
        let mut keys = feed.all_tags();
        keys.extend(feed.all_tools());
        keys.sort();
        keys.dedup();
        for key in keys.into_iter().take(MAX_PROVIDED_TAGS) {
            let (tx, _rx) = oneshot::channel();
            let _ = self
                .cmd_tx
                .send(Command::Provide {
                    key: tag_provider_key(&key),
                    tx,
                })
                .await;
        }
        // Diffusion live en gossipsub.
        let (tx, rx) = oneshot::channel();
        self.send(Command::PublishFeed { data, tx }).await?;
        rx.await.map_err(|_| CoreError::Shutdown)?
    }

    /// Last feed signed by this node, `None` if it never published.
    ///
    /// Fails with [`CoreError::OwnFeedUnknown`] when it did publish but the last feed is not
    /// known here: data directory older than the saved feed, damaged file, or only an older
    /// version seen on the network. Publishing replaces the whole feed, so a caller that extends
    /// it must not go on from there: it would sign over declarations it cannot see.
    /// [`Node::fetch_feed`] on this node's own id recovers it from the network.
    pub fn own_feed(&self) -> CoreResult<Option<Feed>> {
        if self.is_key_blocked(&self.peer_id) {
            return Err(CoreError::Moderated(self.peer_id.to_string()));
        }
        // Same lock order as `publish_feed_with`: never between a seq and its feed.
        let last_seq = self
            .feed_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let feed = self
            .catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .feed_for(&self.peer_id)
            .filter(|f| f.seq >= *last_seq)
            .cloned();
        if feed.is_none() && *last_seq > 0 {
            return Err(CoreError::OwnFeedUnknown { seq: *last_seq });
        }
        Ok(feed)
    }

    /// Saves this node's own feed when it comes back from the network, unless it is older than
    /// the last one signed here. Best-effort: the catalogue already has it for this run.
    fn keep_own_feed(&self, feed: &Feed) {
        let mut last_seq = self
            .feed_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if feed.seq < *last_seq {
            return;
        }
        match own_feed::save(self.blockstore.root(), feed) {
            Ok(()) => *last_seq = feed.seq,
            Err(e) => tracing::warn!("saving the recovered feed failed: {e}"),
        }
    }

    /// Recherche **locale** dans le catalogue reconstruit (titres, tags).
    /// Limite assumée : ne couvre que les feeds que ce nœud a vus passer.
    pub fn search(&self, query: &str) -> Vec<crate::catalog::SearchHit> {
        self.catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .search(query)
    }

    /// Recherche par tag **ou outil** via la DHT (hors gossip) : retrouve les
    /// émetteurs annoncés fournisseurs de cette clé, récupère et vérifie leurs
    /// feeds signés, alimente le catalogue, et renvoie les contenus dont un
    /// tag ou un outil déclaré correspond.
    pub async fn search_tag(&self, tag: &str) -> CoreResult<Vec<crate::catalog::SearchHit>> {
        let tag = crate::feed::normalize_tag(tag);
        if tag.is_empty() {
            return Ok(Vec::new());
        }
        let (tx, rx) = oneshot::channel();
        self.send(Command::GetProviders {
            key: tag_provider_key(&tag),
            tx,
        })
        .await?;
        let issuers = rx.await.map_err(|_| CoreError::Shutdown)?;

        let mut hits = Vec::new();
        for issuer in issuers {
            // `fetch_feed` vérifie signature + émetteur et alimente le catalogue.
            let Ok(Some(feed)) = self.fetch_feed(issuer).await else {
                continue;
            };
            for e in &feed.entries {
                if e.tags.iter().any(|t| t == &tag) || e.provenance.tools.iter().any(|t| t == &tag)
                {
                    if let Ok(cid) = e.cid.parse::<Cid>() {
                        hits.push(crate::catalog::SearchHit {
                            issuer,
                            cid,
                            title: e.title.clone(),
                            tags: e.tags.clone(),
                            provenance: e.provenance.clone(),
                        });
                    }
                }
            }
        }
        Ok(hits)
    }

    /// Récupère le feed d'un créateur depuis la DHT (découverte hors gossip).
    /// Vérifie la signature et l'émetteur, retient le `seq` le plus élevé, et
    /// l'applique au catalogue local. Renvoie `None` si aucun feed valide
    /// trouvé, **ou** si l'émetteur est une clé bloquée (checkpoint
    /// modération, voir `fetch_feed_inner`).
    ///
    /// This node's own feed is also saved on disk (see [`Node::own_feed`]).
    pub async fn fetch_feed(&self, issuer: PeerId) -> CoreResult<Option<Feed>> {
        let feed = fetch_feed_inner(
            &self.cmd_tx,
            &self.catalog,
            &self.catalog_events,
            &self.subscriptions,
            &self.moderation,
            &self.blocked_channels,
            issuer,
        )
        .await?;
        if let Some(feed) = feed.as_ref().filter(|_| issuer == self.peer_id) {
            self.keep_own_feed(feed);
        }
        Ok(feed)
    }

    /// Résout un aperçu de channel par lien (spec 2026-07-23, partie A) :
    /// **catalogue d'abord** (aucun appel réseau si l'émetteur y figure déjà),
    /// sinon [`Node::fetch_feed`] (DHT) puis relecture du catalogue qu'il vient
    /// d'alimenter. Toujours absent après ça → `CoreError::NoProviders`.
    ///
    /// Un channel **bloqué localement reste résolvable** (aperçu autorisé,
    /// `blocked = true`) : c'est un choix délibéré, l'utilisateur qui a bloqué
    /// doit pouvoir revoir ce qu'il a bloqué (ex. avant un déblocage). Mais le
    /// checkpoint de modération à l'ingestion (lot d, `is_key_blocked_inner`)
    /// rejette les feeds d'une clé bloquée *avant* `Catalog::apply` — donc
    /// `fetch_feed` renvoie systématiquement `None` pour une clé bloquée (voir
    /// `fetch_feed_from_key_blocked_issuer_returns_none`, contrat déjà testé,
    /// à ne pas casser). Pour rester cohérent avec CE rejet tout en honorant
    /// « bloqué reste résolvable », `resolve_channel` interroge la DHT
    /// lui-même via `fetch_verified_feed_from_dht` (même vérification
    /// signature/émetteur que `fetch_feed`, mais SANS le filtre modération) et
    /// construit l'aperçu directement depuis ce `Feed` — sans jamais
    /// l'insérer au catalogue via `Catalog::apply`.
    ///
    /// `subscribed` reflète l'état réel des abonnements ; pour un bloqué il
    /// est toujours faux, le blocage désabonnant (lot d) — aucun abonnement
    /// implicite n'est créé ou supposé ici, l'aperçu est un instantané pur.
    ///
    /// Même nuance pour un émetteur INCONNU mais non bloqué, sur un catalogue
    /// déjà à sa borne anti-DoS (1024, `Catalog::apply`) : l'insertion est
    /// refusée silencieusement par `fetch_feed`, la relecture ne retrouve donc
    /// rien — on construit alors l'aperçu depuis le `Feed` déjà vérifié plutôt
    /// que de supposer la relecture systématiquement gagnante (borne du
    /// catalogue ≠ échec de résolution).
    ///
    /// Discipline verrous : les instantanés (catalogue, abonnements, blocage)
    /// sont pris et relâchés avant tout `.await` — `catalog_entries()`,
    /// `subscriptions_snapshot()` et `is_key_blocked_inner` sont toutes des
    /// fonctions synchrones qui clonent puis relâchent leur verrou en interne.
    pub async fn resolve_channel(&self, issuer: PeerId) -> CoreResult<ChannelPreview> {
        // 1. Catalogue d'abord : aucun réseau si l'entrée est déjà connue.
        if let Some(entry) = self
            .catalog_entries()
            .into_iter()
            .find(|e| e.issuer == issuer)
        {
            let subscribed = self.subscriptions_snapshot().contains(&issuer);
            let blocked = is_key_blocked_inner(&self.moderation, &self.blocked_channels, &issuer);
            return Ok(ChannelPreview {
                issuer,
                channel: entry.channel,
                items: entry.items,
                subscribed,
                blocked,
            });
        }

        // 2. Absent du catalogue. Une clé bloquée n'y entrera jamais (rejet à
        // l'ingestion, lot d) : chemin dédié, sans `Catalog::apply`.
        if is_key_blocked_inner(&self.moderation, &self.blocked_channels, &issuer) {
            let feed = fetch_verified_feed_from_dht(&self.cmd_tx, issuer)
                .await?
                .ok_or_else(|| CoreError::NoProviders(issuer.to_string()))?;
            return Ok(ChannelPreview {
                issuer,
                channel: feed.channel.clone(),
                items: catalog_items_from_feed(&feed),
                subscribed: false, // le blocage désabonne (lot d).
                blocked: true,
            });
        }

        // 3. Clé non bloquée : `fetch_feed` alimente déjà le catalogue en cas
        // de succès — MAIS `Catalog::apply` refuse un émetteur inconnu et non
        // souscrit si le catalogue est déjà à sa borne anti-DoS (1024
        // émetteurs, `fetch_feed_inner` ignore ce refus silencieusement).
        // La borne du catalogue n'est PAS un échec de résolution : plutôt que
        // supposer que la relecture retrouvera forcément l'entrée (ce qui
        // paniquait ici auparavant, un `unwrap`/`expect` réseau atteignable
        // depuis la FFI par un simple lien collé sur un catalogue plein), on
        // retombe sur le `Feed` déjà vérifié pour construire l'aperçu si la
        // relecture ne le trouve pas — même chemin que la clé bloquée
        // ci-dessus, sans jamais réinsérer ni réessayer.
        let feed = self
            .fetch_feed(issuer)
            .await?
            .ok_or_else(|| CoreError::NoProviders(issuer.to_string()))?;
        let subscribed = self.subscriptions_snapshot().contains(&issuer);
        if let Some(entry) = self
            .catalog_entries()
            .into_iter()
            .find(|e| e.issuer == issuer)
        {
            return Ok(ChannelPreview {
                issuer,
                channel: entry.channel,
                items: entry.items,
                subscribed,
                blocked: false,
            });
        }
        Ok(ChannelPreview {
            issuer,
            channel: feed.channel.clone(),
            items: catalog_items_from_feed(&feed),
            subscribed,
            blocked: false,
        })
    }

    /// Ingestion : segmente `input` en HLS via ffmpeg, stocke chaque segment
    /// (CID, checkpoint modération #1 via `put_block` — sans annonce, voir
    /// ADR 0012) et un manifeste (checkpoint modération #1 via `add`, annoncé
    /// comme root), puis renvoie le CID du manifeste (l'identité du
    /// « contenu »).
    pub async fn ingest_file(&self, input: &Path) -> CoreResult<Cid> {
        let work = tempfile::tempdir().map_err(CoreError::Io)?;
        let playlist = ingest::run_ffmpeg_hls(input, work.path(), 4).await?;
        let m3u8 = tokio::fs::read_to_string(&playlist).await?;
        let (target, segs) = ingest::parse_playlist(&m3u8, work.path())?;

        let mut segments = Vec::with_capacity(segs.len());
        let mut segment_cids = Vec::with_capacity(segs.len());
        let mut total_bytes = 0u64;
        for (path, duration) in segs {
            let bytes = tokio::fs::read(&path).await?;
            // Modération #1 + store, PAS d'annonce : le root annoncé est le
            // manifeste construit ci-dessous (annonce par racine, ADR 0012).
            let cid = self.put_block(&bytes).await?;
            total_bytes += self.blockstore.size_of(&cid).unwrap_or(bytes.len() as u64);
            segment_cids.push(cid.to_string());
            segments.push(HlsSegment {
                cid: cid.to_string(),
                duration,
            });
        }
        let manifest = HlsManifest::new(target, segments);
        let manifest_cid = self.add(manifest.to_json()?.as_bytes()).await?;
        total_bytes += self.blockstore.size_of(&manifest_cid).unwrap_or(0);

        // Contenu propre : retenu au SeedIndex, ÉPINGLÉ d'office (jamais
        // évincé sous quota) — c'est le créateur, il seed toujours ce qu'il
        // publie lui-même (spec channels lot c). Garde `contains_manifest` :
        // `SeedIndex::insert` ne déduplique PAS (elle pousse toujours une
        // nouvelle entrée) — un ré-ingest du même contenu (même manifeste,
        // même CID) ne doit pas compter deux fois ses octets dans le quota.
        // L'épinglage, lui, est idempotent (`BTreeSet::insert`) et refait
        // dans tous les cas.
        {
            let mut idx = self
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let manifest_cid_str = manifest_cid.to_string();
            if !idx.contains_manifest(&manifest_cid_str) {
                idx.insert(
                    self.peer_id.to_string(),
                    SeededPublication {
                        manifest_cid: manifest_cid_str.clone(),
                        segment_cids,
                        total_bytes,
                        order: 0, // ignoré par `insert`, réassigné par l'index.
                    },
                );
            }
            idx.pin(&manifest_cid_str);
            if let Err(e) = seeding::save_seed_index(&self.blockstore, &idx) {
                tracing::warn!("persistance de l'index de seed échouée: {e}");
            }
        }
        let _ = self.seed_events.send(());
        Ok(manifest_cid)
    }

    /// Ouvre une session de lecture progressive : récupère et parse le
    /// manifeste (→ `Moderated`/`NotFound` sortent ici), démarre serveur et
    /// ordonnanceur, rend l'URL de la playlist VOD. Politique `Seed` si le
    /// manifeste appartient à un channel souscrit (comme `fetch_hls`) **ou**
    /// si « seed de ce que je regarde » est actif et que l'émetteur est
    /// identifiable au catalogue ; `Stream` sinon (cache de session éphémère,
    /// rien au blockstore).
    ///
    /// **Sans émetteur, pas de seed** (spec persistance §3) : un manifeste
    /// ouvert par CID nu qui n'apparaît dans aucune entrée du catalogue reste
    /// en `Stream` même si le réglage est actif — l'index de seed est indexé
    /// par émetteur, une publication sans émetteur n'aurait ni ligne dans
    /// l'index, ni purge au désabonnement, ni étage d'éviction.
    pub async fn open_stream(&self, manifest_cid: Cid) -> CoreResult<StreamSessionInfo> {
        // Émetteur retenu pour ce manifeste : un émetteur SOUSCRIT prime
        // (voir [`Node::catalog_entry_for_manifest`]) — lister un CID ne
        // prouve rien, et un tiers ne doit pas pouvoir faire retomber la
        // lecture d'un abonnement en `Stream` en listant son manifeste.
        let entry = self.catalog_entry_for_manifest(&manifest_cid);
        let subscribed = entry
            .as_ref()
            .is_some_and(|e| self.subscriptions_snapshot().contains(&e.issuer));
        // Regardé (hors abonnement) : retenu sous le MÊME quota, mais indexé
        // par la session elle-même à sa complétion — le round-robin du seed
        // proactif ne visite que les abonnements.
        let watched = self.seed_watched() && !subscribed && entry.is_some();
        let policy = if subscribed || watched {
            StorePolicy::Seed
        } else {
            StorePolicy::Stream
        };
        let issuer_to_index = if watched {
            entry.as_ref().map(|e| e.issuer)
        } else {
            None
        };
        let bytes = self.get_with(manifest_cid, policy).await?;
        let manifest = HlsManifest::from_json(&bytes)?;
        let id = self.stream_next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let dir = stream::streams_root(&self.blockstore).join(id.to_string());
        let (session, info) = StreamSession::open(
            id,
            manifest_cid,
            &manifest,
            policy,
            dir,
            self.blockstore.clone(),
            self.fetcher(),
            self.stream_events.clone(),
            self.seed_wake.clone(),
            issuer_to_index,
            self.seed_now.clone(),
        )
        .await?;
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, session);
        let _ = self.stream_events.send(id);
        Ok(info)
    }

    /// Ferme une session (idempotent) : serveur arrêté, boucle annulée,
    /// répertoire de session supprimé.
    ///
    /// **Purge des orphelins** (spec persistance §4) : une session `Seed`
    /// **hors abonnement** (« ce que je regarde ») fermée AVANT sa complétion
    /// n'entre jamais à l'index de seed — ses blocs déjà récupérés
    /// grossiraient le magasin hors de toute comptabilité de quota. Ils sont
    /// donc retirés ici, manifeste compris, sauf ceux qu'une publication
    /// encore indexée référence (garde de `remove_unshared_blocks`). Une
    /// session d'un channel **souscrit** garde son comportement : le seed
    /// proactif complètera la publication plus tard.
    pub async fn close_stream(&self, id: u64) {
        let session = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        if let Some(mut session) = session {
            let dir = session.dir().to_path_buf();
            // Avant TOUTE lecture de l'état : une récupération qui se
            // terminerait pendant l'énumération laisserait un bloc orphelin
            // (voir `StreamSession::abort_fetch`).
            session.abort_fetch().await;
            let action = session.take_close_action();
            drop(session);
            if let Some(action) = action {
                self.settle_watched_session(action);
            }
            if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                tracing::debug!("purge du répertoire de session {id}: {e}");
            }
            let _ = self.stream_events.send(id);
        }
    }

    /// Tranche le sort des blocs d'une session **regardée** qu'on ferme
    /// (spec persistance §4). L'appelant détient le jeton de la session
    /// (voir [`StreamSession::take_close_action`]), donc personne d'autre
    /// n'agira sur ces blocs.
    ///
    /// Trois issues, dans cet ordre :
    /// 1. **Rien** si la publication est déjà indexée (course gagnée par
    ///    `seed_loop`) ou si son manifeste est **épinglé** — un pin n'a pas
    ///    besoin d'une ligne d'index pour valoir ([`Node::pin_content`]
    ///    épingle un manifeste qu'il soit retenu ou non), et « un manifeste
    ///    épinglé n'est jamais évincé » vaut aussi ici.
    /// 2. **Réémission** de la demande d'indexation si la session est
    ///    complète : c'est le cas « je ferme l'app juste après la fin de la
    ///    vidéo », où la session disparaît avant que `seed_loop` ait traité
    ///    (ou même reçu) sa demande. Le `Node`, lui, détient l'émetteur du
    ///    canal et survit à la session.
    /// 3. **Purge** sinon : session incomplète, ou demande impossible à
    ///    (ré)émettre — des blocs hors index, hors quota et jamais
    ///    réannoncés ne doivent pas rester.
    fn settle_watched_session(&self, action: stream::WatchedSessionClose) {
        let settled = {
            let idx = self
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let manifest = &action.publication.manifest_cid;
            idx.contains_manifest(manifest) || idx.is_pinned(manifest)
        };
        if settled {
            return;
        }
        if action.complete
            && self
                .seed_now
                .try_send((action.issuer, action.manifest_cid))
                .is_ok()
        {
            return;
        }
        remove_unshared_blocks(&self.blockstore, &self.seed_index, &[action.publication]);
    }

    /// État d'une session ; inconnue → `BlockNotFound` (mappé `NotFound`).
    pub fn stream_status(&self, id: u64) -> CoreResult<StreamStatus> {
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .map(StreamSession::status)
            .ok_or_else(|| CoreError::BlockNotFound(format!("session de lecture {id}")))
    }

    /// Tics de session (`id`) à chaque changement d'état — point d'accroche du
    /// `StreamListener` FFI, même patron que `subscribe_seed`.
    pub fn subscribe_stream(&self) -> tokio::sync::broadcast::Receiver<u64> {
        self.stream_events.subscribe()
    }

    /// Reconstruit un HLS jouable depuis un manifeste : récupère le manifeste et
    /// tous ses segments (checkpoint #2 via `get`), les écrit dans `out_dir` et
    /// génère un `index.m3u8`. Renvoie le chemin du playlist.
    pub async fn fetch_hls(&self, manifest_cid: Cid, out_dir: &Path) -> CoreResult<PathBuf> {
        match self.fetch_hls_inner(manifest_cid, out_dir).await {
            Ok(playlist) => Ok(playlist),
            Err(e) => {
                // Pas de sortie partielle : un segment manquant/refusé ne doit
                // pas laisser de `.ts` orphelins sans `index.m3u8` jouable.
                let _ = tokio::fs::remove_dir_all(out_dir).await;
                Err(e)
            }
        }
    }

    async fn fetch_hls_inner(&self, manifest_cid: Cid, out_dir: &Path) -> CoreResult<PathBuf> {
        // Politique : `Seed` si le manifeste appartient à un channel souscrit
        // (suivi actif — on veut le resservir), `Stream` sinon (simple
        // consultation, ex. Explorer) — le retrait de seed-what-you-consume ne
        // doit pas priver un channel suivi de sa réplication. On retient aussi
        // l'émetteur de l'entrée souscrite : c'est l'issuer correct pour
        // enregistrer la publication au SeedIndex ci-dessous (finding M1).
        let subscribed_issuer = self
            .catalog_subscribed()
            .into_iter()
            .find(|e| e.cids.contains(&manifest_cid))
            .map(|e| e.issuer);
        let policy = if subscribed_issuer.is_some() {
            StorePolicy::Seed
        } else {
            StorePolicy::Stream
        };
        let bytes = self.get_with(manifest_cid, policy).await?;
        let manifest = HlsManifest::from_json(&bytes)?;
        tokio::fs::create_dir_all(out_dir).await?;
        for seg in &manifest.segments {
            let cid: Cid = seg.cid.parse().map_err(CoreError::Cid)?;
            // Indice de racine (ADR 0012) : les segments ne sont pas annoncés,
            // ce sont les fournisseurs du manifeste qui les servent.
            let data = self.get_with_root(cid, policy, Some(manifest_cid)).await?;
            tokio::fs::write(out_dir.join(format!("{}.ts", seg.cid)), &data).await?;
        }
        let playlist = out_dir.join("index.m3u8");
        tokio::fs::write(&playlist, manifest.to_m3u8()).await?;

        // M1 (revue finale lot c) : `get_with(Seed)` ci-dessus met déjà le
        // manifeste en cache et le réannonce (les segments, récupérés sous un
        // indice de racine, sont seulement mis en cache — jamais réannoncés,
        // annonce par racine, ADR 0012), mais ne touchait pas le SeedIndex —
        // la publication restait invisible du quota (`storage_stats`) et
        // survivait à un désabonnement (`unsubscribe` ne purge que ce que le
        // SeedIndex connaît). On l'y enregistre si elle n'y est pas déjà.
        if let Some(issuer) = subscribed_issuer {
            self.register_seeded_publication(issuer, manifest_cid, &manifest);
        }

        Ok(playlist)
    }

    /// Enregistre au SeedIndex une publication déjà récupérée en politique
    /// `Seed` par [`Node::fetch_hls_inner`] (finding M1) : sans cela, le
    /// contenu était mis en cache et réannoncé par `get_with(Seed)` mais
    /// restait absent du SeedIndex — ni compté au quota, ni purgé à un
    /// désabonnement ultérieur. Octets mesurés via `Blockstore::size_of` (les
    /// blocs sont déjà en cache à cet appel), publication NON épinglée
    /// (mêmes règles d'éviction qu'une publication seedée proactivement).
    /// No-op si déjà indexée (ex. seedée entre-temps par la boucle
    /// proactive).
    ///
    /// Compromis assumé : ce chemin n'applique PAS le quota (`make_room_for`)
    /// — une lecture au premier plan (« regarder maintenant ») n'est pas
    /// retenue par la borne à l'insertion, `used` peut donc la dépasser
    /// temporairement. L'éviction de la boucle proactive rétablit la borne au
    /// prochain passage qui aura besoin de place.
    fn register_seeded_publication(
        &self,
        issuer: PeerId,
        manifest_cid: Cid,
        manifest: &HlsManifest,
    ) {
        let manifest_key = manifest_cid.to_string();
        let mut idx = self
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idx.contains_manifest(&manifest_key) {
            return;
        }
        let segment_cids: Vec<String> = manifest.segments.iter().map(|s| s.cid.clone()).collect();
        let mut total_bytes = self.blockstore.size_of(&manifest_cid).unwrap_or(0);
        for seg in &segment_cids {
            if let Ok(cid) = seg.parse::<Cid>() {
                total_bytes += self.blockstore.size_of(&cid).unwrap_or(0);
            }
        }
        idx.insert(
            issuer.to_string(),
            SeededPublication {
                manifest_cid: manifest_key,
                segment_cids,
                total_bytes,
                order: 0, // ignoré par `insert`, réassigné par l'index.
            },
        );
        if let Err(e) = seeding::save_seed_index(&self.blockstore, &idx) {
            tracing::warn!("persistance de l'index de seed échouée: {e}");
        }
        drop(idx);
        let _ = self.seed_events.send(());
    }

    /// Instantané des entrées du catalogue reconstruit (un feed par émetteur).
    pub fn catalog_entries(&self) -> Vec<CatalogEntry> {
        self.catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries()
    }

    /// Entrée de catalogue qui revendique ce manifeste, s'il en existe une —
    /// c'est ce qui donne un ÉMETTEUR à une publication lue, donc une ligne
    /// possible dans l'index de seed (spec persistance §3).
    ///
    /// **Un émetteur SOUSCRIT prime sur tous les autres.** Lister un CID ne
    /// prouve pas qu'on le possède (invariant anti-censure du lot d) :
    /// n'importe quel pair peut publier un feed listant le manifeste d'un
    /// tiers. Or `Catalog::entries()` dérive d'une `HashMap`, donc son ordre
    /// n'est pas déterministe : élire « la première entrée trouvée » ferait
    /// dépendre d'un aléa la politique de stockage d'une lecture
    /// d'abonnement — un tiers qui liste le manifeste d'un créateur suivi
    /// suffirait à faire retomber sa lecture en `Stream` une fois sur deux
    /// (plus rien en cache, plus d'annonce). D'où le tri explicite ci-dessous.
    fn catalog_entry_for_manifest(&self, manifest_cid: &Cid) -> Option<CatalogEntry> {
        let candidates: Vec<CatalogEntry> = self
            .catalog_entries()
            .into_iter()
            .filter(|e| e.cids.contains(manifest_cid))
            .collect();
        let subs = self.subscriptions_snapshot();
        candidates
            .iter()
            .find(|e| subs.contains(&e.issuer))
            .cloned()
            .or_else(|| candidates.into_iter().next())
    }

    /// Instantané (non trié) des abonnements — usage interne (exemption de
    /// borne du catalogue, cf. `Catalog::apply`).
    fn subscriptions_snapshot(&self) -> HashSet<PeerId> {
        self.subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// S'abonne à un émetteur (channel) : persiste immédiatement (état privé,
    /// spec channels §2 — jamais publié sur le réseau), puis déclenche un
    /// `fetch_feed` **best-effort** en tâche de fond (ne bloque pas le retour ;
    /// la boucle de suivi périodique prendra le relais si ce coup d'essai
    /// échoue).
    ///
    /// Refuse un émetteur bloqué — **localement** (tâche 3, message "channel
    /// bloqué localement") OU par **denylist** (tâche 2, message "channel
    /// banni par denylist") — via `CoreError::Moderated` (et non
    /// `CoreError::Moderation`, réservée aux erreurs de format/signature des
    /// denylists elles-mêmes) pour que le contrat FFI v8 remonte bien
    /// `FfiError::Moderated` (UX « refus volontaire »), pas `InvalidInput`
    /// (UX « erreur de saisie ») — cf. `From<CoreError> for FfiError`. Ce
    /// refus symétrique ferme un cas d'amplification : sans lui,
    /// `subscribe()` exempterait l'émetteur de la borne du catalogue
    /// (`subscribed` dans `Catalog::apply`) alors même que ses feeds y sont
    /// de toute façon rejetés à l'ingestion (voir `fetch_feed_inner`/
    /// `handle_feed_message`) — un abonné aurait aussi fait tourner
    /// `follow_loop` en pure perte pour cet émetteur indéfiniment.
    pub fn subscribe(&self, issuer: PeerId) -> CoreResult<()> {
        if self
            .blocked_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&issuer)
        {
            return Err(CoreError::Moderated("channel bloqué localement".into()));
        }
        if is_key_blocked_inner(&self.moderation, &self.blocked_channels, &issuer) {
            return Err(CoreError::Moderated("channel banni par denylist".into()));
        }
        {
            let mut subs = self
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            subs.insert(issuer);
            save_subscriptions(&self.blockstore, &subs)?;
        }
        let cmd_tx = self.cmd_tx.clone();
        let catalog = self.catalog.clone();
        let catalog_events = self.catalog_events.clone();
        let subscriptions = self.subscriptions.clone();
        let moderation = self.moderation.clone();
        let blocked_channels = self.blocked_channels.clone();
        tokio::spawn(async move {
            if let Err(e) = fetch_feed_inner(
                &cmd_tx,
                &catalog,
                &catalog_events,
                &subscriptions,
                &moderation,
                &blocked_channels,
                issuer,
            )
            .await
            {
                tracing::debug!("fetch immédiat à l'abonnement échoué pour {issuer}: {e}");
            }
        });
        Ok(())
    }

    /// Se désabonne d'un émetteur : persiste immédiatement, puis purge du
    /// SeedIndex les publications NON épinglées de ce channel (spec channels
    /// lot c) — les blocs correspondants sont supprimés du magasin, SAUF
    /// ceux encore référencés par une autre publication indexée (`all_cids`
    /// de l'index restant). Le feed déjà appliqué au catalogue n'est pas
    /// rétroactivement retiré (le catalogue reste un instantané "meilleur
    /// effort" de ce que le nœud a vu).
    pub fn unsubscribe(&self, issuer: PeerId) -> CoreResult<()> {
        {
            let mut subs = self
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            subs.remove(&issuer);
            save_subscriptions(&self.blockstore, &subs)?;
        }

        let evicted = {
            let mut idx = self
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let evicted = idx.purge_issuer(&issuer.to_string(), true);
            if !evicted.is_empty() {
                if let Err(e) = seeding::save_seed_index(&self.blockstore, &idx) {
                    tracing::warn!("persistance de l'index de seed échouée: {e}");
                }
            }
            evicted
        };
        if !evicted.is_empty() {
            remove_unshared_blocks(&self.blockstore, &self.seed_index, &evicted);
            let _ = self.seed_events.send(());
        }
        // Réveille `seed_loop` même si rien n'a été purgé (ex. désabonnement
        // d'un émetteur sans publication indexée) : la place libérée par une
        // purge peut suffire à faire rentrer une publication ailleurs
        // sautée faute de quota, ET `seed_loop` vide `quota_blocked` sur
        // cette branche (cf. son `tokio::select!`) — sans ce réveil, une
        // publication mémorisée bloquée resterait sautée indéfiniment même
        // après que le désabonnement a libéré son quota.
        let _ = self.seed_wake.send(());
        Ok(())
    }

    /// Abonnements courants, triés (stabilité d'affichage).
    pub fn subscriptions(&self) -> Vec<PeerId> {
        self.subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// Bloque un channel LOCALEMENT (tâche 3) : préférence strictement privée
    /// de ce nœud — invisible partout pour lui, plus jamais retéléchargé.
    /// **Aucun effet réseau** : pas de rapport, pas de record signé, rien
    /// publié (contrairement au blocage par denylist, tâche 2, qui est un
    /// choix fédéré partagé). Persiste immédiatement, désabonne si souscrit,
    /// puis purge catalogue + SeedIndex + blockstore de ce que ce nœud avait
    /// lui-même attribué à cet émetteur — **pins compris**, la modération
    /// locale outrepasse les pins comme la modération par denylist (réutilise
    /// `purge_blocked_issuer`, mécanisme partagé avec la tâche 2). Notifie
    /// `catalog_events` et `seed_events` (UI : le channel doit disparaître
    /// immédiatement des deux vues, seedée ou non).
    pub async fn block_channel(&self, issuer: PeerId) -> CoreResult<()> {
        {
            let mut set = self
                .blocked_channels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            set.insert(issuer);
            save_blocked_channels(&self.blockstore, &set)?;
        }
        // Le blocage lui-même est déjà durablement persisté ci-dessus : un
        // échec de persistance du retrait d'abonnement (best-effort comme
        // ailleurs dans ce module, ex. `seed_index`/`feed_seq`) ne doit pas
        // faire échouer tout le blocage ni laisser un état mémoire/disque
        // incohérent (finding M1 — ni `?` après une mutation déjà appliquée
        // en mémoire, ni blocage rapporté en échec alors qu'il a réussi).
        {
            let mut subs = self
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if subs.remove(&issuer) {
                if let Err(e) = save_subscriptions(&self.blockstore, &subs) {
                    tracing::warn!(
                        "persistance du désabonnement (blocage local de {issuer}) échouée: {e}"
                    );
                }
            }
        }
        let entry_cids: Vec<Cid> = self
            .catalog_entries()
            .into_iter()
            .find(|e| e.issuer == issuer)
            .map(|e| e.cids)
            .unwrap_or_default();
        self.purge_blocked_issuer(issuer, &entry_cids).await;
        let _ = self.catalog_events.send(());
        let _ = self.seed_events.send(());
        Ok(())
    }

    /// Débloque un channel bloqué localement : retire la préférence. Rien
    /// n'est retéléchargé automatiquement — le contenu revient naturellement
    /// via gossip/DHT au prochain feed reçu de cet émetteur (comme n'importe
    /// quel émetteur non souscrit et non encore vu).
    pub fn unblock_channel(&self, issuer: PeerId) -> CoreResult<()> {
        let mut set = self
            .blocked_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        set.remove(&issuer);
        save_blocked_channels(&self.blockstore, &set)?;
        Ok(())
    }

    /// Channels bloqués localement, triés (stabilité d'affichage — même
    /// patron que `subscriptions`).
    pub fn blocked_channels(&self) -> Vec<PeerId> {
        self.blocked_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// Épingle un manifeste : exempté d'éviction par le seed proactif (lot c),
    /// qu'il soit ou non déjà retenu par `seed_loop`.
    pub fn pin(&self, manifest_cid: Cid) -> CoreResult<()> {
        let mut idx = self
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.pin(&manifest_cid.to_string());
        seeding::save_seed_index(&self.blockstore, &idx)
    }

    /// Retire l'épinglage d'un manifeste (redevient évictable sous quota).
    pub fn unpin(&self, manifest_cid: Cid) -> CoreResult<()> {
        let mut idx = self
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.unpin(&manifest_cid.to_string());
        seeding::save_seed_index(&self.blockstore, &idx)
    }

    /// `(publications_seedées, publications_totales_du_feed_courant)` pour un
    /// émetteur : mesure la couverture du seed proactif sur son feed courant
    /// tel que connu du catalogue local (pas nécessairement souscrit).
    pub fn seed_status(&self, issuer: PeerId) -> (u64, u64) {
        let Some(entry) = self
            .catalog_entries()
            .into_iter()
            .find(|e| e.issuer == issuer)
        else {
            return (0, 0);
        };
        let (seeded, total, _pinned) = self.seed_coverage(&entry.cids);
        (seeded, total)
    }

    /// `(publications_seedées, publications_totales, pins)` pour une liste de
    /// CIDs **déjà résolue** (ex. `entry.cids` d'une entrée de catalogue en
    /// main) — un seul verrou `seed_index`, sans re-parcourir le catalogue.
    /// `seed_status`/`pinned_manifests_of` s'appuient dessus pour un appel
    /// isolé par PeerId ; la FFI (`catalog_entry_to_ffi`) l'appelle
    /// directement par entrée pour rester O(N) sur tout le catalogue au lieu
    /// de re-cloner le catalogue entier (verrou + reconstruction CRDT) par
    /// entrée, ce qui serait O(N²) (retour de review, tâche c5).
    pub fn seed_coverage(&self, cids: &[Cid]) -> (u64, u64, Vec<Cid>) {
        let idx = self
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut seeded = 0u64;
        let mut pinned = Vec::new();
        for c in cids {
            let s = c.to_string();
            if idx.contains_manifest(&s) {
                seeded += 1;
            }
            if idx.is_pinned(&s) {
                pinned.push(*c);
            }
        }
        (seeded, cids.len() as u64, pinned)
    }

    /// `(octets_utilisés, quota_octets)` — `used` vient du SeedIndex (source
    /// de vérité pour la comptabilité de quota, cf. rapport tâche c4 §Minor),
    /// pas d'un balayage concurrent du blockstore.
    pub fn storage_stats(&self) -> (u64, u64) {
        let used = self
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total_bytes();
        let quota = *self
            .seed_quota
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (used, quota)
    }

    /// Définit le quota de seed : persiste puis réveille `seed_loop` (une
    /// baisse de quota peut nécessiter une éviction immédiate, une hausse
    /// peut permettre de reprendre des publications sautées faute de place).
    pub fn set_seed_quota(&self, bytes: u64) -> CoreResult<()> {
        {
            let mut quota = self
                .seed_quota
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *quota = bytes;
        }
        seeding::save_seed_quota(&self.blockstore, bytes)?;
        let _ = self.seed_wake.send(());
        Ok(())
    }

    /// CIDs de manifestes de `issuer` (tels que connus du catalogue local)
    /// actuellement épinglés. Sert le contrat FFI v7 (`FfiCatalogEntry.pinned`)
    /// pour un appel isolé par PeerId ; la FFI, elle, appelle `seed_coverage`
    /// directement par entrée (voir sa doc) pour rester O(N) sur le catalogue.
    pub fn pinned_manifests_of(&self, issuer: PeerId) -> Vec<Cid> {
        let Some(entry) = self
            .catalog_entries()
            .into_iter()
            .find(|e| e.issuer == issuer)
        else {
            return Vec::new();
        };
        let (_seeded, _total, pinned) = self.seed_coverage(&entry.cids);
        pinned
    }

    /// Entrées du catalogue restreintes aux émetteurs souscrits.
    pub fn catalog_subscribed(&self) -> Vec<CatalogEntry> {
        let subs = self.subscriptions_snapshot();
        self.catalog_entries()
            .into_iter()
            .filter(|e| subs.contains(&e.issuer))
            .collect()
    }

    /// Injecte un feed tiers directement dans le catalogue local, hors réseau
    /// (tests uniquement : simule la réception d'un feed sans dépendre du
    /// gossip ou de la DHT). Applique le même CHECKPOINT MODÉRATION que les
    /// vrais chemins d'ingestion (`handle_feed_message`/`fetch_feed_inner`) :
    /// signature vérifiée en premier, puis un émetteur bloqué (denylist ou
    /// blocage local de channel) est refusé AVANT `Catalog::apply` — sinon ce
    /// raccourci de test prouverait l'inverse de ce que le checkpoint
    /// garantit en production.
    #[doc(hidden)]
    pub fn apply_feed_for_tests(&self, feed: Feed) -> CoreResult<bool> {
        feed.verify()?;
        let issuer = feed.issuer_peer_id()?;
        if is_key_blocked_inner(&self.moderation, &self.blocked_channels, &issuer) {
            return Err(CoreError::Moderated("émetteur banni".into()));
        }
        let subs = self.subscriptions_snapshot();
        let changed = self
            .catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .apply(feed, &subs)?;
        if changed {
            let _ = self.catalog_events.send(());
        }
        Ok(changed)
    }

    /// Comme [`Node::apply_feed_for_tests`] mais SANS le checkpoint par clé —
    /// contournement explicite, réservé aux tests qui doivent construire un
    /// état « feed d'un émetteur banni présent au catalogue » pour éprouver un
    /// filtre défensif en aval (`republish_known_feeds`). Ne jamais l'utiliser
    /// pour autre chose.
    #[doc(hidden)]
    pub fn apply_feed_unchecked_for_tests(&self, feed: Feed) -> CoreResult<bool> {
        let subs = self.subscriptions_snapshot();
        let changed = self
            .catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .apply(feed, &subs)?;
        if changed {
            let _ = self.catalog_events.send(());
        }
        Ok(changed)
    }

    /// Profil de channel courant (instantané).
    pub fn channel_profile(&self) -> ChannelMeta {
        self.channel_profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Définit le profil de channel : valide les bornes, persiste, puis
    /// republie le feed courant s'il existe (le changement de nom se propage
    /// sans attendre la prochaine publication).
    pub async fn set_channel_profile(&self, meta: ChannelMeta) -> CoreResult<()> {
        if meta.name.len() > crate::feed::MAX_CHANNEL_NAME_LEN
            || meta.description.len() > crate::feed::MAX_CHANNEL_DESC_LEN
        {
            return Err(CoreError::Network("profil de channel hors bornes".into()));
        }
        if let Some(avatar) = &meta.avatar_cid {
            avatar
                .parse::<Cid>()
                .map_err(|_| CoreError::Network("avatar_cid invalide".into()))?;
        }
        let json = serde_json::to_string(&meta)
            .map_err(|e| CoreError::Network(format!("json profil: {e}")))?;
        std::fs::write(channel_profile_path(&self.blockstore), json)?;
        *self
            .channel_profile
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = meta;

        // Republie le feed courant (mêmes entries) pour propager le profil. If the last feed is
        // not known here, signing an older one again would undo later publications: the profile
        // then goes out with the next publication.
        match self.own_feed() {
            Ok(Some(feed)) => self.publish_feed_with(&feed.entries).await?,
            Ok(None) => {}
            Err(e) => tracing::warn!("profile saved but not republished: {e}"),
        }
        Ok(())
    }

    /// Tous les CIDs connus du catalogue.
    pub fn catalog_cids(&self) -> HashSet<Cid> {
        self.catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .all_cids()
    }

    /// Stocke un bloc localement et l'annonce dans la DHT (provider record).
    ///
    /// CHECKPOINT MODÉRATION #1 (ingestion) : un contenu matché est refusé — ni
    /// stocké, ni annoncé.
    pub async fn add(&self, bytes: &[u8]) -> CoreResult<Cid> {
        let cid = cid_for(bytes);
        if self.is_blocked(&cid) {
            return Err(CoreError::Moderated(cid.to_string()));
        }
        let cid = self.blockstore.put(bytes)?;
        self.provide(cid).await?;
        Ok(cid)
    }

    /// Stocke un bloc **sans l'annoncer** — checkpoint modération #1
    /// inchangé (un contenu matché est refusé, ni stocké ni annoncé).
    ///
    /// C'est la voie des SEGMENTS d'un manifeste : seul le root (le
    /// manifeste, ajouté par [`Node::add`]) est annoncé fournisseur, les
    /// segments se récupèrent via l'indice de racine de
    /// [`Node::get_with_root`] (annonce par racine, ADR 0012). Une heure de
    /// vidéo produit ainsi UN provider record, pas plusieurs centaines.
    pub(crate) async fn put_block(&self, bytes: &[u8]) -> CoreResult<Cid> {
        let cid = cid_for(bytes);
        if self.is_blocked(&cid) {
            return Err(CoreError::Moderated(cid.to_string()));
        }
        self.blockstore.put(bytes)
    }

    /// Réannonce dans la DHT les **roots** détenus localement : tout bloc du
    /// blockstore SAUF les segments connus du `SeedIndex` (annonce par
    /// racine, ADR 0012 — manifestes, blocs nus et blocs non indexés restent
    /// annoncés). Indispensable au démarrage d'un seeder : le store de
    /// providers Kademlia est volatile, donc après un redémarrage les roots
    /// détenus ne sont plus annoncés tant qu'on ne les republie pas.
    /// Best-effort racine par racine : un `provide` en échec est journalisé
    /// et sauté, pas propagé — renvoie le nombre de roots RÉELLEMENT
    /// réannoncés (`Ok(0)` si tous ont échoué).
    pub async fn reprovide_all(&self) -> CoreResult<usize> {
        reprovide_all_inner(&self.maintenance_state()).await
    }

    /// Réannonce dans la DHT les feeds SIGNÉS que ce nœud détient
    /// légitimement : le sien propre (s'il a déjà publié — il figure alors
    /// dans son propre catalogue, voir `publish_feed_with`) et ceux des
    /// créateurs **souscrits** présents dans le catalogue. Contrairement à
    /// [`Node::reprovide_all`] (provider records de blocs), ceci re-PUT le
    /// RECORD DE FEED lui-même (`/champinium/feed/<peerid>`) — sans quoi il
    /// s'éteint au TTL du `MemoryStore` Kademlia dès que son émetteur est
    /// hors ligne, y compris si celui-ci a bel et bien publié (voir ADR
    /// 0007). Le nœud ne fait que réémettre les octets déjà signés par
    /// l'émetteur d'origine — sa propre clé n'est jamais engagée pour un
    /// tiers, la signature republiée reste celle du créateur.
    ///
    /// Ne republie QUE les abonnements (jamais tout le catalogue) :
    /// cohérent avec « les abonnés SONT l'infrastructure du créateur » (seuls
    /// ceux qui ont choisi de suivre un émetteur portent la durabilité de son
    /// feed) et borne l'amplification réseau (un nœud avec un catalogue
    /// borné à 1024 émetteurs mais 3 abonnements ne republie que 3 feeds, pas
    /// 1024). Un émetteur bloqué (denylist souscrite ou blocage local de
    /// channel, `is_key_blocked_inner`) est exclu — republier le feed d'une
    /// clé qu'on refuse par ailleurs serait incohérent avec la modération.
    ///
    /// Best-effort (comme `publish_feed_with` : le PUT n'est pas attendu,
    /// juste envoyé à la boucle réseau) ; renvoie le nombre de feeds pour
    /// lesquels un PUT a été émis.
    pub async fn republish_known_feeds(&self) -> CoreResult<usize> {
        republish_known_feeds_inner(&self.maintenance_state()).await
    }

    /// Annonce que ce nœud fournit `cid`. **Ne fait rien** si le CID est bloqué :
    /// s'annoncer fournisseur d'un contenu qu'on refuse de servir serait à la
    /// fois incohérent et un signal au réseau qu'on le détient.
    pub async fn provide(&self, cid: Cid) -> CoreResult<()> {
        provide_inner(&self.cmd_tx, &self.moderation, cid).await
    }

    /// Recherche les fournisseurs d'un CID via la DHT.
    ///
    /// **À appeler sur un ROOT** (manifeste, bloc nu) : depuis l'annonce par
    /// racine (ADR 0012), un segment de manifeste n'a aucun provider record —
    /// la réponse serait vide alors que le contenu est bel et bien disponible
    /// chez les fournisseurs de son manifeste.
    pub async fn get_providers(&self, cid: Cid) -> CoreResult<HashSet<PeerId>> {
        get_providers_inner(&self.cmd_tx, cid).await
    }

    /// Facteur de réplication **mesuré** d'un CID : nombre de fournisseurs
    /// annoncés dans la DHT (soi-même compris). Observabilité de la mitigation
    /// du risque #1 (persistance) : un `get_with(Seed)` doit le faire croître,
    /// un `get` (Stream) par défaut ne le doit plus.
    ///
    /// **À appeler sur un ROOT** (manifeste, bloc nu), comme
    /// [`Node::get_providers`] : un segment n'est plus annoncé (ADR 0012),
    /// son facteur mesuré serait toujours nul. C'est la réplication du
    /// MANIFESTE qui mesure celle d'une publication.
    pub async fn replication_factor(&self, cid: Cid) -> CoreResult<usize> {
        Ok(self.get_providers(cid).await?.len())
    }

    /// Récupère un bloc SANS engager le nœud à le seeder : alias de
    /// [`Node::get_with`] avec [`StorePolicy::Stream`]. C'est le nouveau
    /// défaut depuis le retrait de seed-what-you-consume — un hit local est
    /// toujours servi, mais une récupération réseau n'est ni mise en cache ni
    /// annoncée. Pour l'ancien comportement (stocker + fournir), utiliser
    /// `get_with(cid, StorePolicy::Seed)`.
    pub async fn get(&self, cid: Cid) -> CoreResult<Vec<u8>> {
        self.get_with(cid, StorePolicy::Stream).await
    }

    /// Récupère un bloc : cache local → sinon découverte DHT + transfert + vérif.
    /// Interroge **tous les fournisseurs en parallèle** et retient la première
    /// réponse valide. `policy` gouverne le sort d'un bloc nouvellement récupéré
    /// depuis le réseau : `Seed` le met en cache et — SEULEMENT s'il s'agit d'un
    /// root (`root.is_none()`, voir `get_with_root`/ADR 0012) — le réannonce (le
    /// nœud devient fournisseur) ; un segment récupéré sous un indice de racine
    /// est mis en cache mais jamais annoncé individuellement. `Stream` se
    /// contente de rendre les octets, sans mise en cache ni annonce.
    ///
    /// Exception : si le bloc était présent localement mais **corrompu**, la
    /// réparation stocke toujours, indépendamment de `policy` — le nœud le
    /// détenait déjà légitimement (par `add`/`put_block` ou un
    /// `get_with(Seed)` antérieur) — et ne réannonce que dans le même cas
    /// (`root.is_none()`), la réparation restaurant cet état plutôt que d'en
    /// décider un nouveau.
    ///
    /// CHECKPOINT MODÉRATION #2 (réception) : un contenu matché n'est ni récupéré,
    /// ni mis en cache, ni fourni — quelle que soit `policy` — et le refus est
    /// **signalé** aux pairs (rapport signé sur le topic des signalements,
    /// best-effort).
    pub(crate) async fn get_with(&self, cid: Cid, policy: StorePolicy) -> CoreResult<Vec<u8>> {
        self.get_with_root(cid, policy, None).await
    }

    /// [`Node::get_with`] avec un **indice de racine** (annonce par racine,
    /// ADR 0012). `root` est le CID du manifeste qui liste `cid` quand `cid`
    /// est un segment ; `None` quand `cid` est lui-même un root (manifeste,
    /// bloc nu).
    ///
    /// Les segments n'étant plus annoncés dans la DHT, la découverte se fait
    /// sur les fournisseurs du root — le service de blocs, lui, ne change pas
    /// (tout bloc détenu est servi), ce qui rend l'indice suffisant. Si le
    /// root n'a aucun fournisseur, on retombe sur ceux du CID lui-même
    /// (compat avec un pair qui annoncerait encore par segment).
    ///
    /// Conséquence en politique `Seed` : un bloc récupéré avec un indice de
    /// racine est mis en cache mais **pas** annoncé — le manifeste seul porte
    /// l'annonce de la publication.
    pub(crate) async fn get_with_root(
        &self,
        cid: Cid,
        policy: StorePolicy,
        root: Option<Cid>,
    ) -> CoreResult<Vec<u8>> {
        self.fetcher().get_with(cid, policy, root).await
    }

    /// [`Node::get`] avec un **indice de racine** explicite (annonce par
    /// racine, ADR 0012) : `root` est le CID du manifeste qui liste `cid`
    /// quand celui-ci est un segment, `None` s'il est lui-même un root.
    /// Politique `Stream` (comme `get`) — jamais de mise en cache ni
    /// d'annonce. Point d'entrée public pour un consommateur (le CLI) qui
    /// connaît déjà le manifeste d'un segment et veut éviter un
    /// `NoProviders` inutile : `StorePolicy` restant `pub(crate)`,
    /// `get_with_root` lui-même ne peut pas être exposé tel quel.
    pub async fn get_from(&self, cid: Cid, root: Option<Cid>) -> CoreResult<Vec<u8>> {
        self.get_with_root(cid, StorePolicy::Stream, root).await
    }

    /// Extrait un [`Fetcher`] clonable, indépendant de la poignée `Node` :
    /// utilisé par les tâches de fond (boucle de fetch d'une session de
    /// lecture) qui ne doivent pas retenir le nœud en vie.
    pub(crate) fn fetcher(&self) -> Fetcher {
        Fetcher {
            blockstore: self.blockstore.clone(),
            moderation: self.moderation.clone(),
            cmd_tx: self.cmd_tx.clone(),
            peer_id: self.peer_id,
            keypair: self.keypair.clone(),
            reports: self.reports.clone(),
            #[cfg(feature = "cold-storage")]
            cold: self.cold.clone(),
            cold_retrieval_enabled: self.cold_retrieval_enabled.clone(),
        }
    }

    /// Active/désactive le repli de récupération froide et persiste le choix
    /// (dotfile `.cold_enabled`, à côté des blocs). Débrayable sans
    /// recompiler : coût réseau/monétaire du froid, ou préférence de vie
    /// privée de l'utilisateur.
    pub fn set_cold_retrieval(&self, enabled: bool) -> CoreResult<()> {
        self.cold_retrieval_enabled
            .store(enabled, Ordering::Relaxed);
        save_cold_enabled(&self.blockstore, enabled)
    }

    /// État courant du débrayage de repli froid (vrai par défaut).
    pub fn cold_retrieval_enabled(&self) -> bool {
        self.cold_retrieval_enabled.load(Ordering::Relaxed)
    }

    /// État courant du débrayage mDNS. Défaut si `.mdns_enabled` est absent :
    /// actif pour un nœud ouvert via [`Node::open`] (fronts, CLI) ; inactif
    /// pour tout nœud construit via [`Node::new`]/`with_moderation*`, donc
    /// pour les démons `champinium-seed`/`champinium-bootstrap` — voir
    /// [`Node::build`].
    pub fn mdns_enabled(&self) -> bool {
        self.mdns_enabled.load(Ordering::Relaxed)
    }

    /// Active/désactive la découverte mDNS et persiste le choix (dotfile
    /// `.mdns_enabled`, à côté des blocs). Contrairement à
    /// [`Node::set_cold_retrieval`], **l'effet n'est visible qu'au prochain
    /// démarrage** : le comportement `mdns` est construit une fois pour
    /// toutes par `build_swarm`, avant que ce nœud existe — il n'existe pas
    /// de setter qui rouvrirait/fermerait le socket multicast à chaud sans
    /// reconstruire tout le swarm.
    pub fn set_mdns(&self, enabled: bool) -> CoreResult<()> {
        self.mdns_enabled.store(enabled, Ordering::Relaxed);
        save_mdns_enabled(&self.blockstore, enabled)
    }

    /// État courant du réglage « conserver et resservir ce que je regarde »
    /// (spec persistance §3). **Défaut inactif** : hors abonnement, une
    /// lecture ne laisse rien au magasin tant que l'utilisateur ne l'a pas
    /// demandé.
    pub fn seed_watched(&self) -> bool {
        self.seed_watched.load(Ordering::Relaxed)
    }

    /// Active/désactive le seed de ce qui est regardé et persiste le choix
    /// (dotfile `.seed_watched`). Contrairement à [`Node::set_mdns`], l'effet
    /// est **immédiat** : le réglage n'est lu qu'à l'ouverture d'une session
    /// ([`Node::open_stream`]), donc la prochaine lecture l'applique déjà.
    /// Désactiver n'efface rien de ce qui a déjà été retenu — le quota et
    /// l'éviction s'en chargent (une publication regardée, non épinglée, part
    /// avant celles des abonnements).
    pub fn set_seed_watched(&self, enabled: bool) -> CoreResult<()> {
        self.seed_watched.store(enabled, Ordering::Relaxed);
        save_seed_watched(&self.blockstore, enabled)
    }

    /// Configure le backend [`ColdStore`] de **repli de récupération** — point
    /// d'entrée public pour câbler un `ArweaveColdStore` (ou tout autre backend
    /// de récupération). Le choix du backend concret et de ses gateways reste à
    /// la charge de l'appelant (lot CS-b pour une config utilisateur persistée).
    /// L'archivage étant différé (voir [`crate::coldstore`]), aucun portefeuille
    /// n'est requis : ce backend ne sert que `retrieve`.
    #[cfg(feature = "cold-storage")]
    pub fn with_cold_store(&self, cold: Arc<dyn ColdStore>) -> Self {
        let mut node = self.clone();
        node.cold = Some(cold);
        node
    }

    /// Alias `#[doc(hidden)]` de [`Node::with_cold_store`] — conservé pour les
    /// tests d'intégration du repli froid qui l'appellent déjà.
    #[cfg(feature = "cold-storage")]
    #[doc(hidden)]
    pub fn with_cold_for_tests(&self, cold: Arc<dyn ColdStore>) -> Self {
        self.with_cold_store(cold)
    }

    /// Passerelle de test vers `get_with` : `StorePolicy` est `pub(crate)`
    /// (interne au crate) et les tests d'intégration du repli froid vivent hors
    /// crate — ce point d'entrée `#[doc(hidden)]` expose le seul comportement
    /// observable nécessaire (`seed: bool`) sans élargir l'API publique pour de
    /// vrai.
    #[cfg(feature = "cold-storage")]
    #[doc(hidden)]
    pub async fn get_with_policy_for_tests(&self, cid: Cid, seed: bool) -> CoreResult<Vec<u8>> {
        let policy = if seed {
            StorePolicy::Seed
        } else {
            StorePolicy::Stream
        };
        self.get_with(cid, policy).await
    }

    /// Demande un bloc précis à un pair précis. Les octets reçus sont **vérifiés
    /// contre le CID** avant d'être renvoyés : un pair ne peut pas faire passer un
    /// contenu arbitraire (tout appelant, pas seulement `get`, est protégé).
    pub async fn request_block(&self, peer: PeerId, cid: Cid) -> CoreResult<Vec<u8>> {
        request_block_inner(&self.cmd_tx, peer, cid).await
    }

    async fn send(&self, cmd: Command) -> CoreResult<()> {
        self.cmd_tx.send(cmd).await.map_err(|_| CoreError::Shutdown)
    }
}

/// Chemin du profil de channel persisté (identité éditoriale, spec channels §1).
fn channel_profile_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".channel_profile")
}

/// Charge le profil persisté (défaut si absent/illisible — un profil corrompu
/// ne doit pas empêcher le nœud de démarrer).
fn load_channel_profile(blockstore: &Blockstore) -> ChannelMeta {
    std::fs::read_to_string(channel_profile_path(blockstore))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Chemin du store d'abonnements persisté (état PRIVÉ du nœud — jamais publié
/// sur le réseau, spec channels §2).
fn subscriptions_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".subscriptions")
}

/// Charge les abonnements persistés (vide si absent/illisible — un fichier
/// corrompu ne doit pas empêcher le démarrage). Les entrées individuellement
/// invalides (PeerId mal formé) sont ignorées plutôt que de faire échouer tout
/// le chargement.
fn load_subscriptions(blockstore: &Blockstore) -> BTreeSet<PeerId> {
    std::fs::read_to_string(subscriptions_path(blockstore))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|ids| {
            ids.into_iter()
                .filter_map(|s| s.parse::<PeerId>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Persiste les abonnements (JSON `Vec<String>` trié — `BTreeSet` le garantit).
fn save_subscriptions(blockstore: &Blockstore, subs: &BTreeSet<PeerId>) -> CoreResult<()> {
    let ids: Vec<String> = subs.iter().map(PeerId::to_string).collect();
    let json = serde_json::to_string(&ids)
        .map_err(|e| CoreError::Network(format!("json abonnements: {e}")))?;
    std::fs::write(subscriptions_path(blockstore), json)?;
    Ok(())
}

/// Chemin des éditeurs de denylist souscrits (spec 2026-09-06), à côté des
/// blocs — même patron que `.subscriptions`.
fn denylist_issuers_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".denylist_issuers")
}

/// Charge les éditeurs de denylist souscrits (vide si absent/illisible — un
/// fichier corrompu ne doit pas empêcher le démarrage ; l'éditeur projet est
/// de toute façon réinséré par le constructeur). Les entrées individuellement
/// invalides sont ignorées.
fn load_denylist_issuers(blockstore: &Blockstore) -> BTreeSet<PeerId> {
    std::fs::read_to_string(denylist_issuers_path(blockstore))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|ids| {
            ids.into_iter()
                .filter_map(|s| s.parse::<PeerId>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Persiste les éditeurs de denylist souscrits (JSON `Vec<String>` trié).
fn save_denylist_issuers(blockstore: &Blockstore, issuers: &BTreeSet<PeerId>) -> CoreResult<()> {
    let ids: Vec<String> = issuers.iter().map(PeerId::to_string).collect();
    let json = serde_json::to_string(&ids)
        .map_err(|e| CoreError::Network(format!("json éditeurs de denylist: {e}")))?;
    std::fs::write(denylist_issuers_path(blockstore), json)?;
    Ok(())
}

/// Chemin du débrayage de repli froid persisté (CS-a tâche 3), à côté des
/// blocs — même patron que `.subscriptions`/`.seed_quota`. Ungaté (tâche
/// CS-b 1) : le dotfile est lu/écrit quelle que soit la feature de build.
fn cold_enabled_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".cold_enabled")
}

/// Charge le débrayage persisté (activé par défaut si absent/illisible — un
/// dotfile corrompu ne doit pas empêcher le démarrage, ni couper silencieusement
/// un repli que l'utilisateur attend).
fn load_cold_enabled(blockstore: &Blockstore) -> bool {
    std::fs::read_to_string(cold_enabled_path(blockstore))
        .ok()
        .and_then(|s| s.trim().parse::<bool>().ok())
        .unwrap_or(true)
}

/// Persiste le débrayage de repli froid.
fn save_cold_enabled(blockstore: &Blockstore, enabled: bool) -> CoreResult<()> {
    std::fs::write(cold_enabled_path(blockstore), enabled.to_string())?;
    Ok(())
}

/// Chemin du débrayage mDNS persisté (tâche 2), à côté des blocs — même
/// patron que `.cold_enabled`.
fn mdns_enabled_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".mdns_enabled")
}

/// Charge le débrayage mDNS persisté — `None` si absent/illisible (le
/// défaut, dans ce cas, dépend de l'appelant : `true` pour [`Node::open`],
/// `false` pour tous les autres constructeurs, voir [`Node::build`]).
fn load_mdns_enabled(blockstore: &Blockstore) -> Option<bool> {
    std::fs::read_to_string(mdns_enabled_path(blockstore))
        .ok()
        .and_then(|s| s.trim().parse::<bool>().ok())
}

/// Persiste le débrayage mDNS.
fn save_mdns_enabled(blockstore: &Blockstore, enabled: bool) -> CoreResult<()> {
    std::fs::write(mdns_enabled_path(blockstore), enabled.to_string())?;
    Ok(())
}

/// Chemin du réglage « seed de ce que je regarde » persisté (spec
/// persistance §3), à côté des blocs — même patron que `.mdns_enabled`.
fn seed_watched_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".seed_watched")
}

/// Charge le réglage « seed de ce que je regarde » — **défaut `false`** :
/// retenir hors abonnement consomme le quota de l'utilisateur, ça ne
/// s'active que sur un choix explicite (absent/illisible → désactivé).
fn load_seed_watched(blockstore: &Blockstore) -> bool {
    std::fs::read_to_string(seed_watched_path(blockstore))
        .ok()
        .and_then(|s| s.trim().parse::<bool>().ok())
        .unwrap_or(false)
}

/// Persiste le réglage « seed de ce que je regarde ».
fn save_seed_watched(blockstore: &Blockstore, enabled: bool) -> CoreResult<()> {
    std::fs::write(seed_watched_path(blockstore), enabled.to_string())?;
    Ok(())
}

/// Chemin du store de channels bloqués localement persisté (tâche 3, état
/// PRIVÉ du nœud — jamais publié sur le réseau, même patron que
/// `.subscriptions`).
fn blocked_channels_path(blockstore: &Blockstore) -> PathBuf {
    blockstore.root().join(".blocked_channels")
}

/// Charge les channels bloqués localement (vide si absent/illisible — un
/// fichier corrompu ne doit pas empêcher le démarrage ; entrées
/// individuellement invalides ignorées, même tolérance que
/// `load_subscriptions`).
fn load_blocked_channels(blockstore: &Blockstore) -> BTreeSet<PeerId> {
    std::fs::read_to_string(blocked_channels_path(blockstore))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|ids| {
            ids.into_iter()
                .filter_map(|s| s.parse::<PeerId>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Persiste les channels bloqués localement (JSON `Vec<String>` trié —
/// `BTreeSet` le garantit).
fn save_blocked_channels(blockstore: &Blockstore, blocked: &BTreeSet<PeerId>) -> CoreResult<()> {
    let ids: Vec<String> = blocked.iter().map(PeerId::to_string).collect();
    let json = serde_json::to_string(&ids)
        .map_err(|e| CoreError::Network(format!("json channels bloqués: {e}")))?;
    std::fs::write(blocked_channels_path(blockstore), json)?;
    Ok(())
}

/// Interroge la DHT pour le record de feed de `issuer`, ne retient que le
/// candidat de plus grand `seq` dont la signature ET l'émetteur sont
/// vérifiés. Ne fait AUCUNE vérification de modération — c'est la
/// responsabilité de l'appelant (voir `fetch_feed_inner`, qui l'applique
/// juste après, et `Node::resolve_channel`, qui a besoin du feed d'une clé
/// bloquée sans jamais l'insérer au catalogue).
async fn fetch_verified_feed_from_dht(
    cmd_tx: &mpsc::Sender<Command>,
    issuer: PeerId,
) -> CoreResult<Option<Feed>> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Command::GetRecord {
            key: feed_record_key(&issuer),
            tx,
        })
        .await
        .map_err(|_| CoreError::Shutdown)?;
    let values = rx.await.map_err(|_| CoreError::Shutdown)?;

    let mut best: Option<Feed> = None;
    for value in values {
        let Ok(feed) = Feed::from_json(&value) else {
            continue;
        };
        if feed.verify().is_err() || feed.issuer_peer_id().ok() != Some(issuer) {
            continue;
        }
        if best.as_ref().is_none_or(|b| feed.seq > b.seq) {
            best = Some(feed);
        }
    }
    Ok(best)
}

/// Cœur de `Node::fetch_feed`, factorisé pour être réutilisable par la boucle
/// de suivi périodique (qui ne détient qu'un clone des champs nécessaires, pas
/// un `Node` entier — voir `follow_loop`). Récupère le feed d'un créateur
/// depuis la DHT (via `fetch_verified_feed_from_dht`, signature + émetteur
/// déjà vérifiés), retient le `seq` le plus élevé, l'applique au catalogue
/// (avec exemption de borne s'il est souscrit).
///
/// CHECKPOINT MODÉRATION (ingestion catalogue, finding M2) : si `issuer` est
/// une clé bloquée, le feed trouvé (signature déjà vérifiée) n'est PAS
/// appliqué au catalogue, et la fonction renvoie `Ok(None)` (« aucun feed
/// exploitable », même sémantique que si rien n'avait été trouvé) plutôt que
/// le feed rejeté : un appelant ne doit pas pouvoir distinguer « rien trouvé »
/// de « trouvé mais bloqué », ce qui éviterait toute fuite d'information sur
/// le contenu d'une clé bannie. `Node::resolve_channel` a besoin de ce feed
/// malgré tout (aperçu autorisé pour un bloqué) : il appelle directement
/// `fetch_verified_feed_from_dht`, plus bas niveau, plutôt que cette fonction.
///
/// N'alimente PLUS de registre de CIDs dérivé depuis le contenu du feed
/// (revue post-implémentation, finding critique I2, retiré après la tâche
/// 3) : capturer les CIDs *listés par* une clé bannie et les bloquer
/// aveuglément permettait à cette clé de faire disparaître le contenu d'un
/// tiers innocent en le mentionnant dans son propre feed — lister un CID ne
/// prouve rien sur qui le détient. L'enforcement se limite désormais à ce
/// que ce nœud peut réellement ATTRIBUER à la clé bannie (son entrée de
/// catalogue, son SeedIndex) — voir `purge_blocked_issuer`.
#[allow(clippy::too_many_arguments)]
async fn fetch_feed_inner(
    cmd_tx: &mpsc::Sender<Command>,
    catalog: &Arc<Mutex<Catalog>>,
    catalog_events: &tokio::sync::broadcast::Sender<()>,
    subscriptions: &Arc<Mutex<BTreeSet<PeerId>>>,
    moderation: &Arc<RwLock<Moderation>>,
    blocked_channels: &Arc<Mutex<BTreeSet<PeerId>>>,
    issuer: PeerId,
) -> CoreResult<Option<Feed>> {
    let Some(feed) = fetch_verified_feed_from_dht(cmd_tx, issuer).await? else {
        return Ok(None);
    };
    if is_key_blocked_inner(moderation, blocked_channels, &issuer) {
        return Ok(None);
    }
    let subs: HashSet<PeerId> = subscriptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .copied()
        .collect();
    let changed = catalog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .apply(feed.clone(), &subs);
    if changed.unwrap_or(false) {
        let _ = catalog_events.send(());
    }
    Ok(Some(feed))
}

/// Boucle de suivi actif des channels souscrits (spec channels §2) : à chaque
/// itération, tente un `fetch_feed` pour chaque abonné courant (best-effort,
/// un échec individuel n'interrompt pas la passe), puis dort `follow_interval`
/// avant de recommencer. La toute première itération a lieu **avant** la
/// première attente : elle couvre les abonnements persistés au démarrage
/// (spec : un abonné retrouve ce qui a été publié pendant qu'il était hors
/// ligne).
///
/// `follow_interval` est fixé une fois pour toutes à l'appel (constante de
/// production [`FOLLOW_INTERVAL`], ou surchargée en test via
/// [`Node::with_moderation_and_follow_interval`]) — **pas** un `Arc<Mutex<_>>`
/// mutable après coup : voir le commentaire sur `FOLLOW_INTERVAL` pour la
/// course qu'un tel setter causerait avec cette toute première itération.
///
/// La même boucle suit aussi les **éditeurs de denylist** souscrits (spec
/// 2026-09-06) : une liste de modération est un record DHT comme un feed, et
/// la rafraîchir relève exactement du même besoin (récupérer la version
/// courante d'une clé qu'on suit). Mutualiser la boucle évite une seconde
/// tâche de fond et garantit le même patron de vivacité.
///
/// Ne détient qu'un [`Weak`] marqueur de vivacité : dès que toutes les
/// poignées `Node` sont tombées (donc `alive.upgrade()` échoue), la boucle
/// s'arrête et relâche son clone de `cmd_tx` — sinon la boucle d'évènements ne
/// s'arrêterait jamais (`cmd_rx.recv()` attend que tous les émetteurs tombent).
/// C'est la raison pour laquelle elle reçoit un [`ModerationState`] (des `Arc`
/// isolés) et **jamais** un `Node` cloné, qui créerait ce cycle.
async fn follow_loop(
    alive: Weak<()>,
    state: ModerationState,
    subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
    follow_interval: Duration,
) {
    loop {
        if alive.upgrade().is_none() {
            return;
        }
        let issuers: Vec<PeerId> = subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        for issuer in issuers {
            if let Err(e) = fetch_feed_inner(
                &state.cmd_tx,
                &state.catalog,
                &state.catalog_events,
                &subscriptions,
                &state.moderation,
                &state.blocked_channels,
                issuer,
            )
            .await
            {
                tracing::debug!("suivi périodique de {issuer} échoué: {e}");
            }
        }
        // Passe de suivi des éditeurs de denylist souscrits : la liste projet
        // en fait partie (réinsérée à chaque construction), donc la protection
        // par défaut se met à jour sans release.
        let editors: Vec<PeerId> = state
            .denylist_issuers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect();
        for issuer in editors {
            if let Err(e) = fetch_denylist_inner(&state, issuer).await {
                tracing::debug!("suivi de la denylist de {issuer} échoué: {e}");
            }
        }
        tokio::time::sleep(follow_interval).await;
    }
}

/// Tout ce qu'il faut pour appliquer, purger et suivre des denylists **sans**
/// détenir une poignée `Node`. Même raison d'être que [`Fetcher`] et
/// [`SeedLoopState`] : une tâche de fond qui cloneraient un `Node` retiendrait
/// son `cmd_tx` fort et la boucle d'évènements ne s'arrêterait jamais (voir le
/// commentaire sur `Node::alive`). `Node` en fabrique un à la demande
/// (`Node::moderation_state`) et les méthodes publiques délèguent ici : aucune
/// logique de purge dupliquée entre le chemin manuel et le chemin réseau.
#[derive(Clone)]
struct ModerationState {
    cmd_tx: mpsc::Sender<Command>,
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    catalog: Arc<Mutex<Catalog>>,
    catalog_events: tokio::sync::broadcast::Sender<()>,
    seed_index: Arc<Mutex<SeedIndex>>,
    seed_events: tokio::sync::broadcast::Sender<()>,
    blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Éditeurs de denylist souscrits (persistés `.denylist_issuers`).
    denylist_issuers: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Tic « la modération a effectivement changé » (listes appliquées ou
    /// retirées) — n'est émis qu'après un changement réel, jamais sur une
    /// liste périmée.
    moderation_events: tokio::sync::broadcast::Sender<()>,
}

/// Arrête d'annoncer ce nœud comme fournisseur d'un CID (purge de modération).
/// `libp2p-kad` 0.48 (utilisé par libp2p 0.56) expose
/// `Behaviour::stop_providing` : le provider record LOCAL est retiré
/// immédiatement. Limite assumée : les copies déjà propagées chez des pairs
/// distants ne sont pas rappelées — elles s'éteignent à leur propre expiration
/// TTL (mêmes garanties best-effort que `provide`/`Command::Provide`, pas de
/// garantie de retrait réseau instantané).
async fn stop_providing_inner(cmd_tx: &mpsc::Sender<Command>, cid: Cid) {
    let _ = cmd_tx
        .send(Command::StopProviding {
            key: RecordKey::new(&cid.to_bytes()),
        })
        .await;
}

/// Corps de [`Node::purge_blocked_issuer`] sans `self` (voir sa doc pour les
/// invariants : purge de ce qui est ATTRIBUÉ à l'émetteur seulement, garde
/// des blocs partagés, `stop_providing` sur chaque CID retiré).
async fn purge_blocked_issuer_inner(
    state: &ModerationState,
    issuer: PeerId,
    entry_cids: &[Cid],
) -> usize {
    state
        .catalog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove_issuer(&issuer);

    let evicted = {
        let mut idx = state
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let evicted = idx.purge_issuer(&issuer.to_string(), false);
        if !evicted.is_empty() {
            if let Err(e) = seeding::save_seed_index(&state.blockstore, &idx) {
                tracing::warn!("persistance de l'index de seed échouée: {e}");
            }
        }
        evicted
    };

    // Candidats à la purge : les publications retenues par le SeedIndex
    // (manifeste + segments) ET les CIDs connus du catalogue au moment de
    // l'appel (le feed peut référencer un manifeste jamais réellement
    // seedé chez ce nœud) — tous deux strictement ATTRIBUÉS à `issuer`.
    let mut publications = evicted.clone();
    for cid in entry_cids {
        let manifest_cid = cid.to_string();
        if !publications.iter().any(|p| p.manifest_cid == manifest_cid) {
            publications.push(SeededPublication {
                manifest_cid,
                segment_cids: Vec::new(),
                total_bytes: 0,
                order: 0,
            });
        }
    }

    // Instantané post-retrait du SeedIndex : un CID encore dedans
    // appartient à une publication d'un AUTRE émetteur (partagée) et ne
    // doit ni être purgé, ni voir son annonce de fourniture arrêtée —
    // aucun `.await` entre cette lecture et `remove_unshared_blocks`
    // ci-dessous, qui relit le même état : pas de course possible.
    let remaining: HashSet<String> = state
        .seed_index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .all_cids()
        .into_iter()
        .collect();
    let mut candidate_cids: HashSet<Cid> = HashSet::new();
    for p in &publications {
        if let Ok(cid) = p.manifest_cid.parse::<Cid>() {
            candidate_cids.insert(cid);
        }
        for seg in &p.segment_cids {
            if let Ok(cid) = seg.parse::<Cid>() {
                candidate_cids.insert(cid);
            }
        }
    }
    let mut count = 0usize;
    for cid in &candidate_cids {
        if remaining.contains(&cid.to_string()) {
            continue; // partagé avec un émetteur non bloqué : on ne purge pas.
        }
        if state.blockstore.has(cid) {
            count += 1;
        }
        // Retrait passif de l'annonce de fourniture (M3) : ce nœud
        // arrête simplement de se déclarer fournisseur DHT de ce CID —
        // aucune émission réseau, aucun rapport, rien de signalé aux
        // pairs (cohérent avec le caractère strictement local du
        // blocage tâche 3, et sobre pour la tâche 2).
        stop_providing_inner(&state.cmd_tx, *cid).await;
    }
    remove_unshared_blocks(&state.blockstore, &state.seed_index, &publications);

    if !evicted.is_empty() {
        let _ = state.seed_events.send(());
    }
    count
}

/// Purge rétroactive à appliquer APRÈS qu'une denylist vient d'entrer en
/// vigueur : par **clé** (tout émetteur désormais bloqué, pas seulement les
/// clés de la liste qui vient d'arriver) puis par **CID** (blocs du magasin
/// directement listés). Extraite de `Node::subscribe_denylist` telle quelle,
/// pour que le chemin réseau (`fetch_denylist_inner`, exécuté depuis
/// `follow_loop`, qui ne peut pas détenir un `Node`) applique exactement la
/// même purge que le chemin manuel. Renvoie le nombre de blocs supprimés.
///
/// Banned issuers are looked up in the catalogue **and** in the seed index. The catalogue is
/// rebuilt from the network, so after a restart the persisted index is the only record of who
/// published the retained blocks.
async fn purge_after_denylist_inner(state: &ModerationState) -> CoreResult<usize> {
    let mut purged = 0usize;
    let mut candidates: HashMap<PeerId, Vec<Cid>> = state
        .catalog
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries()
        .into_iter()
        .map(|e| (e.issuer, e.cids))
        .collect();
    let in_catalog: HashSet<PeerId> = candidates.keys().copied().collect();
    let seeded: Vec<PeerId> = state
        .seed_index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .issuers()
        .filter_map(|issuer| issuer.parse().ok())
        .collect();
    for issuer in seeded {
        candidates.entry(issuer).or_default();
    }
    candidates.retain(|issuer, _| {
        is_key_blocked_inner(&state.moderation, &state.blocked_channels, issuer)
    });
    for (issuer, cids) in &candidates {
        purged += purge_blocked_issuer_inner(state, *issuer, cids).await;
    }
    if candidates.keys().any(|issuer| in_catalog.contains(issuer)) {
        let _ = state.catalog_events.send(());
    }

    // --- Purge par CID (comportement historique) : les blocs encore présents
    // et directement listés (les blocs d'émetteurs bloqués ci-dessus ont déjà
    // été retirés, donc jamais recomptés ici).
    for cid in state.blockstore.list()? {
        if is_blocked_inner(&state.moderation, &cid) {
            state.blockstore.remove(&cid)?;
            stop_providing_inner(&state.cmd_tx, cid).await;
            purged += 1;
        }
    }
    Ok(purged)
}

/// Interroge la DHT pour le record de denylist de `issuer` et ne retient que
/// le candidat de plus grand `seq` dont la signature ET l'émetteur sont
/// vérifiés — même patron que [`fetch_verified_feed_from_dht`]. Le `seq` signé
/// (v3) protège les **suiveurs déjà à jour** (LWW en mémoire et en cache) et
/// les **stockeurs** de la clé (`should_store_denylist_record` refuse un
/// rejeu rétrogradé lors du `PutRecord` entrant, finding I1) contre un rejeu
/// d'une version antérieure. Il ne protège PAS un nœud neuf au cache vide qui
/// interrogerait un pair dont le store aurait été rétrogradé avant que ce
/// correctif ne s'applique partout : c'est une limite connue de la
/// distribution par record Kademlia, pas une garantie absolue — voir ADR 0011.
async fn fetch_verified_denylist_from_dht(
    cmd_tx: &mpsc::Sender<Command>,
    issuer: PeerId,
) -> CoreResult<Option<Denylist>> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Command::GetRecord {
            key: denylist_record_key(&issuer),
            tx,
        })
        .await
        .map_err(|_| CoreError::Shutdown)?;
    let values = rx.await.map_err(|_| CoreError::Shutdown)?;

    let mut best: Option<Denylist> = None;
    for value in values {
        let Ok(text) = std::str::from_utf8(&value) else {
            continue;
        };
        let Ok(list) = Denylist::from_json(text) else {
            continue;
        };
        if list.verify().is_err() || list.issuer_peer_id().ok() != Some(issuer) {
            continue;
        }
        if best.as_ref().is_none_or(|b| list.seq > b.seq) {
            best = Some(list);
        }
    }
    Ok(best)
}

/// Cœur de [`Node::fetch_denylist`], factorisé pour être appelable depuis
/// `follow_loop` (qui ne détient pas de `Node`). Récupère la liste vérifiée de
/// plus grand `seq`, l'applique au moteur et — **uniquement si elle est plus
/// récente** que ce qui était connu de cet éditeur — écrit le cache disque,
/// lance la purge rétroactive et émet le tic de modération. Une liste périmée
/// (rejeu) ne touche ni le cache, ni le disque, ni les abonnés du tic.
async fn fetch_denylist_inner(
    state: &ModerationState,
    issuer: PeerId,
) -> CoreResult<Option<Denylist>> {
    let Some(list) = fetch_verified_denylist_from_dht(&state.cmd_tx, issuer).await? else {
        return Ok(None);
    };
    // Seul un éditeur SOUSCRIT a un effet. Sans ce garde, un appel isolé
    // appliquerait une liste qui disparaîtrait du moteur au redémarrage (le
    // constructeur ne recharge que le cache des éditeurs souscrits) alors que
    // sa purge de blocs, elle, est irréversible — et laisserait une entrée de
    // cache orpheline que `republish_known_feeds` ignore de son côté. La liste
    // vérifiée est tout de même renvoyée : c'est ce qui permet de PRÉVISUALISER
    // un éditeur avant de le suivre, sans rien subir de sa liste.
    let subscribed = state
        .denylist_issuers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&issuer);
    if !subscribed {
        return Ok(Some(list));
    }
    // Verrou pris et relâché avant tout `.await` (la purge en fait plusieurs).
    let applied = {
        let mut guard = state
            .moderation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.apply_list(&list)?
    };
    if matches!(applied, Applied::Stale) {
        return Ok(Some(list));
    }
    if let Err(e) = crate::moderation::save_cached_list(state.blockstore.root(), &list) {
        // Le cache n'est qu'une optimisation hors ligne : son échec ne doit
        // pas annuler une liste déjà appliquée en mémoire.
        tracing::warn!("mise en cache de la denylist de {issuer} échouée: {e}");
    }
    if let Err(e) = purge_after_denylist_inner(state).await {
        tracing::warn!("purge rétroactive après denylist de {issuer} échouée: {e}");
    }
    let _ = state.moderation_events.send(());
    Ok(Some(list))
}

// --- Primitives réseau « libres » (paramétrées sur des `Arc` isolés plutôt
// que sur `self: &Node`) — permettent à `seed_loop` de récupérer des blocs
// exactement comme `Node::get_with` sans détenir un `Node` fort (ce qui
// empêcherait la boucle d'évènements de s'arrêter, cf. le commentaire sur
// `alive`). `Node::get_with`/`get_providers`/`provide`/`request_block`
// délèguent à ces mêmes fonctions : aucune logique réseau dupliquée.

fn is_blocked_inner(moderation: &Arc<RwLock<Moderation>>, cid: &Cid) -> bool {
    moderation
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_blocked(cid)
}

/// Vrai si `issuer` est bloqué : par denylist souscrite (`is_blocked_key`,
/// tâche 2) OU par blocage LOCAL de channel (`blocked_channels`, tâche 3) —
/// ensembles fusionnés, même enforcement aux trois checkpoints. Utilisé aux
/// points d'entrée du catalogue (gossip, DHT) pour rejeter les feeds d'une
/// clé bloquée AVANT `Catalog::apply` — voir la doc de `handle_feed_message`
/// pour la justification de ce choix (call site plutôt qu'un paramètre de
/// `apply`).
fn is_key_blocked_inner(
    moderation: &Arc<RwLock<Moderation>>,
    blocked_channels: &Arc<Mutex<BTreeSet<PeerId>>>,
    issuer: &PeerId,
) -> bool {
    moderation
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_blocked_key(issuer)
        || blocked_channels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(issuer)
}

async fn get_providers_inner(
    cmd_tx: &mpsc::Sender<Command>,
    cid: Cid,
) -> CoreResult<HashSet<PeerId>> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Command::GetProviders {
            key: RecordKey::new(&cid.to_bytes()),
            tx,
        })
        .await
        .map_err(|_| CoreError::Shutdown)?;
    rx.await.map_err(|_| CoreError::Shutdown)
}

async fn provide_inner(
    cmd_tx: &mpsc::Sender<Command>,
    moderation: &Arc<RwLock<Moderation>>,
    cid: Cid,
) -> CoreResult<()> {
    if is_blocked_inner(moderation, &cid) {
        return Ok(());
    }
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Command::Provide {
            key: RecordKey::new(&cid.to_bytes()),
            tx,
        })
        .await
        .map_err(|_| CoreError::Shutdown)?;
    rx.await.map_err(|_| CoreError::Shutdown)?
}

async fn request_block_inner(
    cmd_tx: &mpsc::Sender<Command>,
    peer: PeerId,
    cid: Cid,
) -> CoreResult<Vec<u8>> {
    let (tx, rx) = oneshot::channel();
    cmd_tx
        .send(Command::RequestBlock { peer, cid, tx })
        .await
        .map_err(|_| CoreError::Shutdown)?;
    let bytes = rx.await.map_err(|_| CoreError::Shutdown)??;
    if !verify(&cid, &bytes) {
        return Err(CoreError::IntegrityMismatch);
    }
    Ok(bytes)
}

async fn emit_report_inner(
    cmd_tx: &mpsc::Sender<Command>,
    reports: &Arc<Mutex<ReportBook>>,
    keypair: &Keypair,
    cid: &Cid,
    reason: &str,
) {
    let Ok(report) = Report::build_signed(keypair, cid, reason) else {
        return;
    };
    {
        let mut book = reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = book.apply(&report);
    }
    let Ok(json) = report.to_json() else { return };
    let (tx, _rx) = oneshot::channel();
    let _ = cmd_tx
        .send(Command::PublishReport {
            data: json.into_bytes(),
            tx,
        })
        .await;
}

/// Cœur de `Node::get_with` (voir sa documentation) — factorisé pour être
/// appelable depuis `seed_loop` sans détenir un `Node` entier.
///
/// CHECKPOINT MODÉRATION #2 (réception) : uniquement `moderation.is_blocked`
/// (CID directement listé par une denylist). Il n'y a PLUS de dérivé
/// "CIDs connus d'une clé bannie" (retiré, finding critique I2) — lister un
/// CID dans son feed ne prouve rien sur qui le détient réellement ; bloquer
/// aveuglément sur cette base permettrait à une clé bannie de faire
/// disparaître le contenu d'un tiers innocent en le mentionnant. La clé
/// bannie elle-même reste sans effet (son feed n'entre jamais au catalogue,
/// cf. `fetch_feed_inner`/`handle_feed_message`, et son stock connu est purgé
/// par `purge_blocked_issuer`) ; un CID individuel reste bloqué uniquement
/// s'il figure explicitement dans une denylist.
#[allow(clippy::too_many_arguments)]
async fn get_with_inner(
    blockstore: &Blockstore,
    moderation: &Arc<RwLock<Moderation>>,
    cmd_tx: &mpsc::Sender<Command>,
    self_peer_id: PeerId,
    keypair: &Keypair,
    reports: &Arc<Mutex<ReportBook>>,
    cid: Cid,
    policy: StorePolicy,
    root: Option<Cid>,
) -> CoreResult<Vec<u8>> {
    if is_blocked_inner(moderation, &cid) {
        emit_report_inner(cmd_tx, reports, keypair, &cid, "denylist").await;
        return Err(CoreError::Moderated(cid.to_string()));
    }
    let mut repairing_corruption = false;
    if blockstore.has(&cid) {
        match blockstore.get(&cid) {
            Ok(bytes) => return Ok(bytes),
            Err(CoreError::IntegrityMismatch) => {
                tracing::warn!("bloc local corrompu, re-téléchargement: {cid}");
                repairing_corruption = true;
            }
            Err(e) => return Err(e),
        }
    }
    // Annonce par racine (ADR 0012) : les segments ne sont pas annoncés — ce
    // sont les fournisseurs de leur ROOT (le manifeste) qu'on interroge, et
    // tout bloc détenu reste servi sur `/champinium/block/1.0.0`. Un second
    // groupe de candidats (fournisseurs du CID nu) sert de repli : un bloc
    // nu, un pair annonçant encore par segment, OU — cas important — un
    // manifeste dont AUCUN fournisseur ne détient plus le segment demandé
    // (`inflight` s'épuise sans succès). Sans ce second essai, le repli de
    // stockage froid (déclenché uniquement sur `NoProviders`, jamais sur
    // `BlockNotFound`) deviendrait inatteignable pour un segment perdu par
    // tous les détenteurs du manifeste (issue I1, revue finale).
    let root_providers = get_providers_inner(cmd_tx, root.unwrap_or(cid)).await?;
    let mut tried: std::collections::HashSet<PeerId> = std::collections::HashSet::new();
    let root_candidates: Vec<PeerId> = root_providers
        .into_iter()
        .filter(|peer| *peer != self_peer_id)
        .collect();
    tried.extend(root_candidates.iter().copied());

    if let Some(bytes) = first_valid_block_inner(cmd_tx, root_candidates, cid).await {
        if repairing_corruption || policy == StorePolicy::Seed {
            blockstore.put(&bytes)?;
            // Annonce par racine (ADR 0012) : un bloc récupéré SOUS un
            // indice de racine est un segment — mis en cache pour être
            // resservi, jamais annoncé. Seul un root (`root.is_none()`)
            // l'est.
            if root.is_none() {
                let _ = provide_inner(cmd_tx, moderation, cid).await;
            }
        }
        return Ok(bytes);
    }

    // Le groupe racine est épuisé (ou vide dès le départ). `root.is_none()` :
    // pas de second groupe possible, `tried` vide veut dire qu'aucun pair
    // n'a même pu être interrogé (couvre aussi le cas dégénéré « seul
    // fournisseur = soi », issue I1) → `NoProviders` ; sinon `BlockNotFound`.
    if root.is_none() {
        return if tried.is_empty() {
            Err(CoreError::NoProviders(cid.to_string()))
        } else {
            Err(CoreError::BlockNotFound(cid.to_string()))
        };
    }

    // Repli (root.is_some()) : fournisseurs du CID nu, moins ceux déjà
    // essayés sous le root — couvre un bloc nu, un pair annonçant encore par
    // segment, OU un manifeste dont AUCUN fournisseur ne détient plus le
    // segment demandé (issue I1). Un repli vide signifie qu'il n'existe
    // aucun autre chemin P2P à tenter : c'est le signal `NoProviders` qui
    // rebranche le repli de récupération froide (ADR 0008) ; un repli
    // non-vide qui échoue quand même reste `BlockNotFound`.
    let fallback_providers = get_providers_inner(cmd_tx, cid).await?;
    let fallback_candidates: Vec<PeerId> = fallback_providers
        .into_iter()
        .filter(|peer| *peer != self_peer_id && !tried.contains(peer))
        .collect();
    if fallback_candidates.is_empty() {
        return Err(CoreError::NoProviders(cid.to_string()));
    }
    if let Some(bytes) = first_valid_block_inner(cmd_tx, fallback_candidates, cid).await {
        if repairing_corruption || policy == StorePolicy::Seed {
            blockstore.put(&bytes)?;
            if root.is_none() {
                let _ = provide_inner(cmd_tx, moderation, cid).await;
            }
        }
        return Ok(bytes);
    }
    Err(CoreError::BlockNotFound(cid.to_string()))
}

/// Interroge `peers` en parallèle pour `cid` et retient la première réponse
/// valide (le CID a déjà été vérifié par `request_block_inner`) ; `None` si
/// `peers` est vide ou si tous ont échoué (fournisseur hors ligne, bloc
/// absent chez lui, etc).
async fn first_valid_block_inner(
    cmd_tx: &mpsc::Sender<Command>,
    peers: Vec<PeerId>,
    cid: Cid,
) -> Option<Vec<u8>> {
    let mut inflight: FuturesUnordered<_> = peers
        .into_iter()
        .map(|peer| request_block_inner(cmd_tx, peer, cid))
        .collect();
    while let Some(result) = inflight.next().await {
        match result {
            Ok(bytes) => return Some(bytes),
            Err(e) => tracing::debug!("fournisseur rejeté pour {cid}: {e}"),
        }
    }
    None
}

/// Repli de récupération froide (ADR 0008, CS-a tâche 3) : appelé par
/// `Node::get_with` uniquement quand `get_with_inner` a épuisé le P2P
/// (`NoProviders`). `retrieve` a déjà vérifié le CID (spec « repli, pas un
/// CDN ») ; re-vérifier via `blockstore.put` (content-addressed) reste
/// gratuit et défensif. `Ok(None)` (introuvable au froid aussi) propage
/// `NoProviders` — jamais une erreur pour une simple absence.
///
/// CHECKPOINT MODÉRATION #2 : identique au chemin P2P — un contenu matché
/// n'est ni mis en cache ni fourni, quelle que soit `policy`, et le refus
/// est signalé (best-effort) aux pairs.
#[cfg(feature = "cold-storage")]
#[allow(clippy::too_many_arguments)]
async fn cold_fallback_inner(
    blockstore: &Blockstore,
    moderation: &Arc<RwLock<Moderation>>,
    cmd_tx: &mpsc::Sender<Command>,
    reports: &Arc<Mutex<ReportBook>>,
    keypair: &Keypair,
    cold: &Arc<dyn ColdStore>,
    cid: Cid,
    policy: StorePolicy,
    root: Option<Cid>,
) -> CoreResult<Vec<u8>> {
    let Some(bytes) = cold.retrieve(cid).await? else {
        return Err(CoreError::NoProviders(cid.to_string()));
    };
    if is_blocked_inner(moderation, &cid) {
        emit_report_inner(cmd_tx, reports, keypair, &cid, "denylist").await;
        return Err(CoreError::Moderated(cid.to_string()));
    }
    // Défense en profondeur : `cold` est un `dyn ColdStore` — la vérification
    // du CID ne doit pas dépendre de la discipline interne d'une implémentation
    // tierce. `retrieve` est censé l'avoir déjà fait (spec), mais le point de
    // service (surtout `Stream`, qui ne repasse PAS par `blockstore.put`,
    // content-addressed) ne doit JAMAIS rendre des octets non vérifiés — un
    // backend froid menteur ou bogué est traité comme un fournisseur absent.
    if !verify(&cid, &bytes) {
        tracing::warn!("backend froid: octets ne correspondant pas au CID {cid}, rejetés");
        return Err(CoreError::NoProviders(cid.to_string()));
    }
    if policy == StorePolicy::Seed {
        blockstore.put(&bytes)?;
        // Même règle que le chemin P2P (annonce par racine, ADR 0012) : la
        // RÉCUPÉRATION froide est inchangée (`retrieve` reçoit toujours le CID
        // du bloc), mais l'ANNONCE suit le root — un segment reconstitué
        // depuis le froid est mis en cache, jamais annoncé.
        if root.is_none() {
            let _ = provide_inner(cmd_tx, moderation, cid).await;
        }
    }
    Ok(bytes)
}

/// Supprime du magasin les blocs de `publications` qui ne sont référencés par
/// AUCUNE publication encore retenue dans `seed_index` (vérifié via
/// `all_cids` — un segment peut en théorie être partagé entre publications).
/// Utilisé après une purge/éviction, jamais avant : `seed_index` doit déjà
/// refléter l'état post-retrait au moment de l'appel.
fn remove_unshared_blocks(
    blockstore: &Blockstore,
    seed_index: &Arc<Mutex<SeedIndex>>,
    publications: &[SeededPublication],
) {
    let remaining: HashSet<String> = {
        let idx = seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        idx.all_cids().into_iter().collect()
    };
    for publication in publications {
        let mut cids = vec![publication.manifest_cid.clone()];
        cids.extend(publication.segment_cids.iter().cloned());
        for cid_str in cids {
            if remaining.contains(&cid_str) {
                continue;
            }
            if let Ok(cid) = cid_str.parse::<Cid>() {
                let _ = blockstore.remove(&cid);
            }
        }
    }
}

/// État partagé de la boucle de seed proactif (lot c) : des `Arc`/clones
/// isolés, jamais un `Node` entier (voir le commentaire sur `alive` /
/// `follow_loop` — un `Node` fort empêcherait la boucle d'évènements de
/// jamais s'arrêter).
struct SeedLoopState {
    cmd_tx: mpsc::Sender<Command>,
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    catalog: Arc<Mutex<Catalog>>,
    subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Channels bloqués localement : seule invalidation possible d'une
    /// publication **regardée** hors abonnement au point de commit (un
    /// abonnement, lui, se lit dans `subscriptions`).
    blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
    seed_index: Arc<Mutex<SeedIndex>>,
    seed_quota: Arc<Mutex<u64>>,
    seed_events: tokio::sync::broadcast::Sender<()>,
    reports: Arc<Mutex<ReportBook>>,
    keypair: Keypair,
    peer_id: PeerId,
    /// Manifestes déjà tentés et sautés faute de place sous le quota courant
    /// (en mémoire seulement, jamais persisté). Évite de re-tenter — donc de
    /// re-fetcher-puis-annuler — la même publication doomed à chaque tic :
    /// gaspillage réseau, et source d'un flake observé en test (le rollback
    /// laisse une fenêtre où le bloc réapparaît juste avant d'être retiré à
    /// nouveau). Vidé par `seed_loop` chaque fois qu'un évènement (catalogue
    /// ou quota) suggère que la situation a pu changer — pas sur un simple
    /// tic d'intervalle, qui ne change rien à lui seul.
    quota_blocked: Arc<Mutex<HashSet<String>>>,
}

/// Fait de la place pour `extra` octets supplémentaires sous le quota
/// courant, au profit d'un candidat dont la réplication mesurée est
/// `candidate_replication` : si `total_bytes() + extra` dépasse déjà le
/// quota, évince (ordre [`eviction_order`], réplication mesurée en DHT pour
/// chaque candidat évictable) jusqu'à rentrer dans le quota. Renvoie `false`
/// si, même après avoir épuisé tous les candidats évictables (non épinglés),
/// ça ne rentre toujours pas — la publication en cours doit alors être
/// sautée.
///
/// **Dampening anti-oscillation** (retour de review) : une éviction n'a lieu
/// que si la victime potentielle a une réplication STRICTEMENT supérieure à
/// celle du candidat (`victime > candidat`, jamais `>=`). Sans ce garde-fou,
/// deux publications à réplication ÉGALE et un quota qui n'en tient qu'une
/// s'évincent mutuellement à chaque passe (P2 évince P1, la passe suivante
/// visite les manifestes dans un ordre différent, P1 évince P2, etc. —
/// re-téléchargement sans fin, `quota_blocked` ne s'engage jamais puisque
/// chaque tentative individuelle "réussit" en évinçant l'autre). Avec le
/// garde-fou : à réplication égale (ou si le candidat est LUI-MÊME mieux
/// répliqué que la victime potentielle, donc moins légitime à la garder),
/// aucune éviction n'a lieu — le candidat est sauté et mémorisé dans
/// `quota_blocked` par l'appelant, ce qui fixe le résultat de la passe
/// (premier arrivé, premier servi) jusqu'au prochain évènement catalogue/quota.
async fn make_room_for(state: &SeedLoopState, extra: u64, candidate_replication: usize) -> bool {
    // Étage d'éviction (spec persistance §5) : les publications d'émetteurs
    // non souscrits partent avant celles des abonnements. Relu à chaque appel
    // — un désabonnement en cours de passe doit compter tout de suite.
    let subscribed: HashSet<String> = state
        .subscriptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(PeerId::to_string)
        .collect();
    let quota = *state
        .seed_quota
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let used = state
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total_bytes();
        // Strict : `extra` (déjà engagé par la publication en cours, pas
        // encore indexé) doit laisser AU MOINS un peu de marge, faute de quoi
        // le prochain bloc (de taille encore inconnue) ferait dépasser le
        // quota à coup sûr. `<=` laisserait passer un quota tout juste
        // consommé par ce qui est déjà en vol.
        if used.saturating_add(extra) < quota {
            return true;
        }
        let candidates: Vec<String> = {
            let idx = state
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            eviction_order(&idx, &HashMap::new(), &subscribed)
                .into_iter()
                .map(|p| p.manifest_cid.clone())
                .collect()
        };
        if candidates.is_empty() {
            return false;
        }
        // Réplication mesurée en DHT pour CHAQUE candidat évictable (spec :
        // l'éviction préfère faire partir ce qui est déjà bien répliqué
        // ailleurs) — recalculée à chaque tour puisque l'ensemble change.
        let mut replication = HashMap::new();
        for manifest_cid in &candidates {
            if let Ok(cid) = manifest_cid.parse::<Cid>() {
                let count = get_providers_inner(&state.cmd_tx, cid)
                    .await
                    .map(|peers| peers.len())
                    .unwrap_or(0);
                replication.insert(manifest_cid.clone(), count);
            }
        }
        let victim = {
            let idx = state
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            eviction_order(&idx, &replication, &subscribed)
                .first()
                .map(|p| p.manifest_cid.clone())
        };
        let Some(victim) = victim else {
            return false;
        };
        let victim_replication = replication.get(&victim).copied().unwrap_or(0);
        if victim_replication <= candidate_replication {
            // La victime potentielle n'est pas MOINS légitime à rester
            // seedée que le candidat (réplication égale ou même inférieure)
            // — pas d'éviction. Voir le commentaire de dampening ci-dessus.
            return false;
        }
        evict_publication(state, &victim);
    }
}

/// Retire une publication du SeedIndex et ses blocs devenus orphelins.
fn evict_publication(state: &SeedLoopState, manifest_cid: &str) {
    let removed = {
        let mut idx = state
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = idx.remove_publication(manifest_cid);
        if removed.is_some() {
            if let Err(e) = seeding::save_seed_index(&state.blockstore, &idx) {
                tracing::warn!("persistance de l'index de seed échouée: {e}");
            }
        }
        removed
    };
    if let Some((_, publication)) = removed {
        remove_unshared_blocks(&state.blockstore, &state.seed_index, &[publication]);
    }
}

/// Récupère et retient (SeedIndex) une publication (manifeste + segments)
/// sous quota : manifeste puis chaque segment manquant, chacun via
/// `get_with_inner(Seed)` (mise en cache + annonce), en faisant de la place
/// (`make_room_for`) avant chaque récupération qui ferait grossir le magasin.
/// Si aucune éviction ne suffit à faire de la place, la publication est
/// abandonnée : tout bloc déjà récupéré pour elle pendant cette tentative
/// (jamais indexé, donc jamais compté dans `total_bytes`) est retiré du
/// magasin — pas d'accumulation silencieuse hors comptabilité.
/// Décision du point de commit du seed proactif, isolée en fonction PURE pour
/// être testable sans simuler la course TOCTOU (finding revue finale lot d) :
/// une publication fraîchement seedée n'est committée à l'index QUE si
/// l'intention qui la justifiait tient toujours (`wanted_by_intent`) ET que
/// son émetteur n'est pas banni par denylist. Le ban prime sur l'intention
/// (`subscribe_denylist` ne désabonne pas — sans ce «&& !banni» une
/// publication d'une clé bannie en cours de seed survivrait à la purge).
///
/// `wanted_by_intent` dépend de l'origine, calculé par l'appelant : pour le
/// seed proactif c'est « toujours abonné » (le blocage local est couvert,
/// `block_channel` désabonne) ; pour une publication **regardée** hors
/// abonnement (spec persistance §3) c'est « pas bloqué localement », l'unique
/// signal d'invalidation dont dispose ce chemin.
fn seed_still_wanted(wanted_by_intent: bool, key_banned: bool) -> bool {
    wanted_by_intent && !key_banned
}

/// Corps du seed d'une publication (voir la doc de [`seed_still_wanted`]).
///
/// `watched` distingue les deux origines : `false` = passe du seed proactif
/// sur un channel **souscrit** ; `true` = publication **regardée** hors
/// abonnement (spec persistance §3), dont la légitimité ne vient pas d'un
/// abonnement mais de la lecture elle-même — le point de commit ci-dessous en
/// tient compte.
async fn seed_publication(
    state: &SeedLoopState,
    issuer: PeerId,
    manifest_cid: Cid,
    watched: bool,
) -> CoreResult<()> {
    // Réplication du candidat lui-même, mesurée UNE fois et réutilisée pour
    // tout le reste de cette tentative (manifeste + chaque segment) — le
    // dampening anti-oscillation de `make_room_for` compare la victime
    // potentielle à CE candidat, pas à un segment particulier.
    let candidate_replication = get_providers_inner(&state.cmd_tx, manifest_cid)
        .await
        .map(|peers| peers.len())
        .unwrap_or(0);
    if !make_room_for(state, 0, candidate_replication).await {
        // Même le manifeste ne rentre pas et rien n'est évictable (ou rien
        // d'assez répliqué pour justifier une éviction) : on ne tente même
        // pas la récupération réseau.
        skip_for_quota(state, manifest_cid, watched);
        return Ok(());
    }
    let manifest_bytes = get_with_inner(
        &state.blockstore,
        &state.moderation,
        &state.cmd_tx,
        state.peer_id,
        &state.keypair,
        &state.reports,
        manifest_cid,
        StorePolicy::Seed,
        None, // le manifeste EST le root : récupéré et annoncé comme tel.
    )
    .await?;
    let manifest = HlsManifest::from_json(&manifest_bytes)?;
    let mut fetched_cids = vec![manifest_cid.to_string()];
    // Octets déjà engagés par CETTE tentative, pas encore comptés dans
    // `seed_index.total_bytes()` (l'insertion n'a lieu qu'en fin de fonction,
    // une fois la publication complète) — passés en `extra` à `make_room_for`
    // pour que le quota tienne compte de ce qui est déjà en train d'être
    // récupéré, pas seulement de ce qui est déjà indexé.
    let mut fetched_bytes = state.blockstore.size_of(&manifest_cid).unwrap_or(0);

    for seg in &manifest.segments {
        let cid: Cid = match seg.cid.parse() {
            Ok(c) => c,
            Err(e) => {
                remove_unindexed_fetch(state, &fetched_cids);
                return Err(CoreError::Cid(e));
            }
        };
        // Quota vérifié pour CHAQUE segment, qu'il soit déjà local ou non :
        // une publication **regardée** a tous ses blocs en place (la session
        // les a récupérés en `Seed`), donc une garde `!has(&cid)` ici
        // court-circuiterait tout contrôle et laisserait le quota dépassé de
        // la taille d'une publication entière. Ce n'est pas un contrôle
        // gratuit sur le chemin proactif non plus : un segment déjà présent
        // pèse le même poids une fois la publication indexée. Seule la
        // récupération RÉSEAU reste conditionnée à l'absence du bloc, et
        // `get_with_inner` s'en charge lui-même (il rend les octets locaux
        // sans toucher au réseau quand le bloc est déjà là).
        if !make_room_for(state, fetched_bytes, candidate_replication).await {
            // Plus de place et rien à évincer : publication sautée, on
            // nettoie ce qui a été récupéré pour elle jusqu'ici.
            remove_unindexed_fetch(state, &fetched_cids);
            skip_for_quota(state, manifest_cid, watched);
            return Ok(());
        }
        match get_with_inner(
            &state.blockstore,
            &state.moderation,
            &state.cmd_tx,
            state.peer_id,
            &state.keypair,
            &state.reports,
            cid,
            StorePolicy::Seed,
            // Segment : découvert via les fournisseurs du manifeste, mis en
            // cache pour être resservi mais JAMAIS annoncé (ADR 0012).
            Some(manifest_cid),
        )
        .await
        {
            Ok(_) => {
                fetched_cids.push(cid.to_string());
                fetched_bytes += state.blockstore.size_of(&cid).unwrap_or(0);
            }
            Err(e) => {
                remove_unindexed_fetch(state, &fetched_cids);
                return Err(e);
            }
        }
    }

    let total_bytes = fetched_bytes;
    let segment_cids: Vec<String> = manifest.segments.iter().map(|s| s.cid.clone()).collect();
    // Point de COMMIT : les fetchs réseau ci-dessus ont pu durer — entre-temps
    // un `register_seeded_publication` (lecture au premier plan) a pu indexer
    // la même publication, ou un désabonnement/blocage/ban a pu purger
    // l'émetteur. Sans re-validation ici, une insertion retardataire
    // ressusciterait dans l'index une publication déjà purgée (métadonnées
    // orphelines, stats faussées, blocs réannoncés — course observée en test).
    // Deux verdicts d'invalidation : (1) plus abonné — couvre désabonnement ET
    // blocage local (`block_channel` désabonne) ; (2) clé bannie par denylist —
    // `subscribe_denylist` NE désabonne PAS, donc `subs.contains` resterait
    // vrai : sans ce second test, une publication d'une clé bannie en cours de
    // seed survivrait à la purge rétroactive (TOCTOU, finding revue finale d).
    // Ordre des verrous : abonnements PUIS index, comme partout ailleurs.
    let key_banned = state
        .moderation
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_blocked_key(&issuer);
    let committed = {
        // Origine `watched` : l'émetteur n'est PAS souscrit par définition —
        // ce qui invaliderait la publication ici est un blocage décidé
        // pendant la récupération. `is_key_blocked_inner` est le helper
        // unique de cette règle (blocage local ET ban de clé fusionnés), le
        // même qu'aux autres checkpoints : le dupliquer ici ferait un
        // troisième endroit à maintenir si la règle évolue.
        let wanted_by_intent = if watched {
            !is_key_blocked_inner(&state.moderation, &state.blocked_channels, &issuer)
        } else {
            state
                .subscriptions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&issuer)
        };
        if !seed_still_wanted(wanted_by_intent, key_banned) {
            false
        } else {
            let mut idx = state
                .seed_index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Doublon (l'autre chemin a gagné la course) : les blocs sont
            // partagés avec la copie indexée, rien à insérer ni à retirer.
            if !idx.contains_manifest(&manifest_cid.to_string()) {
                idx.insert(
                    issuer.to_string(),
                    SeededPublication {
                        manifest_cid: manifest_cid.to_string(),
                        segment_cids,
                        total_bytes,
                        order: 0, // ignoré par `insert`, réassigné par l'index.
                    },
                );
                if let Err(e) = seeding::save_seed_index(&state.blockstore, &idx) {
                    tracing::warn!("persistance de l'index de seed échouée: {e}");
                }
            }
            true
        }
    };
    if !committed {
        // L'émetteur n'est plus voulu (désabonné, bloqué ou banni) : la
        // tentative est abandonnée et ses
        // blocs non indexés sont retirés (ceux partagés avec une publication
        // indexée survivent via la garde `all_cids` de `remove_unindexed_fetch`).
        remove_unindexed_fetch(state, &fetched_cids);
        return Ok(());
    }
    let _ = state.seed_events.send(());
    Ok(())
}

/// Publication sautée faute de place évictable. Seul le chemin PROACTIF
/// mémorise le manifeste dans `quota_blocked` : c'est `seed_channel` qui
/// consulte cet ensemble, à chaque passe de round-robin, pour ne pas
/// re-fetcher-puis-annuler la même publication condamnée. Une publication
/// **regardée** n'est jamais retentée d'elle-même (elle n'arrive que par une
/// demande nommée de session) — l'y inscrire ne servirait à rien et ferait
/// grossir un ensemble non borné pour rien ; c'est
/// [`seed_watched_publication`] qui purge ses blocs.
fn skip_for_quota(state: &SeedLoopState, manifest_cid: Cid, watched: bool) {
    if !watched {
        mark_quota_blocked(state, manifest_cid);
    }
}

/// Mémorise qu'une publication a été sautée faute de place évictable, pour
/// éviter de la retenter à chaque tic tant que rien n'a changé (cf. le
/// commentaire sur `SeedLoopState::quota_blocked`).
fn mark_quota_blocked(state: &SeedLoopState, manifest_cid: Cid) {
    state
        .quota_blocked
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(manifest_cid.to_string());
}

/// Retire du magasin les blocs récupérés pour une tentative de publication
/// abandonnée — ils ne sont jamais entrés dans `seed_index` (l'insertion n'a
/// lieu qu'en fin de `seed_publication`), donc `remove_unshared_blocks`
/// (qui vérifie contre `seed_index.all_cids()`) les retire tous, sauf ceux
/// qu'une AUTRE publication déjà indexée référencerait par ailleurs.
fn remove_unindexed_fetch(state: &SeedLoopState, fetched_cids: &[String]) {
    let placeholder = SeededPublication {
        manifest_cid: fetched_cids.first().cloned().unwrap_or_default(),
        segment_cids: fetched_cids.iter().skip(1).cloned().collect(),
        total_bytes: 0,
        order: 0,
    };
    remove_unshared_blocks(&state.blockstore, &state.seed_index, &[placeholder]);
}

/// Seed (au sens `seed_publication`) les publications non encore retenues du
/// feed courant d'un émetteur, en itérant `entry.cids` en ordre INVERSE.
///
/// **Pas de garantie temporelle** (correction post-review) : `entry.cids`
/// vient de `feed.entries`, dans l'ordre où l'émetteur les a passées à
/// `publish_feed`/`publish_feed_with` — rien dans `feed.rs`/`catalog.rs` ne
/// contraint cet ordre à être chronologique. En pratique, le chemin
/// « publier tout » de `champinium-cli` (`publish`/`republish`) construit ses
/// CIDs depuis `Blockstore::list()`, qui énumère `std::fs::read_dir` SANS
/// tri — un ordre de système de fichiers, sans rapport avec l'ordre
/// d'ingestion. L'inversion ici est donc une heuristique (« si quelqu'un
/// republie systématiquement en ajoutant en fin de liste, ça favorise le
/// contenu récent ») et PAS une garantie « le plus récent d'abord ». Un vrai
/// ordre de récence nécessiterait un horodatage porté par `FeedEntry` — hors
/// périmètre de cette tâche, noté comme suite possible dans le rapport.
async fn seed_channel(state: &SeedLoopState, issuer: PeerId) {
    let entry = {
        let cat = state
            .catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cat.entries().into_iter().find(|e| e.issuer == issuer)
    };
    let Some(entry) = entry else { return };
    for manifest_cid in entry.cids.into_iter().rev() {
        let manifest_cid_str = manifest_cid.to_string();
        let already_seeded = state
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_manifest(&manifest_cid_str);
        if already_seeded {
            continue;
        }
        let known_blocked = state
            .quota_blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&manifest_cid_str);
        if known_blocked {
            continue;
        }
        if let Err(e) = seed_publication(state, issuer, manifest_cid, false).await {
            tracing::debug!("seed proactif: échec pour {manifest_cid} ({issuer}): {e}");
        }
    }
}

/// Une passe complète : round-robin sur les channels souscrits (démarre à un
/// index différent à chaque appel — `round_robin`, renvoyé mis à jour — pour
/// qu'un channel gourmand en publications manquantes ne prive pas
/// systématiquement les autres d'un tour).
async fn seed_pass(state: &SeedLoopState, round_robin: usize) -> usize {
    let issuers: Vec<PeerId> = {
        let subs = state
            .subscriptions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subs.iter().copied().collect()
    };
    if issuers.is_empty() {
        return 0;
    }
    let start = round_robin % issuers.len();
    for offset in 0..issuers.len() {
        let issuer = issuers[(start + offset) % issuers.len()];
        seed_channel(state, issuer).await;
    }
    round_robin.wrapping_add(1)
}

/// Boucle de seed proactif des channels souscrits (spec channels lot c) : une
/// passe (`seed_pass`) à chaque itération, puis attend soit `seed_interval`,
/// soit un évènement catalogue (nouvelle publication à seeder promptement),
/// soit un réveil explicite (`seed_wake`, ex. changement de quota via
/// `Node::set_seed_quota`). Comme `follow_loop` : la toute première passe a
/// lieu AVANT toute attente (rattrapage au démarrage), et la boucle ne tient
/// qu'un [`Weak`] marqueur de vivacité — jamais un `Node` fort.
/// La branche `seed_now` sert le « seed de ce que je regarde » (spec
/// persistance §3) : une publication NOMMÉE, d'un émetteur non souscrit, que
/// le round-robin ne visiterait jamais.
async fn seed_loop(
    alive: Weak<()>,
    state: SeedLoopState,
    mut catalog_events: tokio::sync::broadcast::Receiver<()>,
    mut seed_wake: tokio::sync::broadcast::Receiver<()>,
    mut seed_now: mpsc::Receiver<(PeerId, Cid)>,
    seed_interval: Duration,
) {
    let mut round_robin: usize = 0;
    loop {
        if alive.upgrade().is_none() {
            return;
        }
        round_robin = seed_pass(&state, round_robin).await;
        tokio::select! {
            _ = tokio::time::sleep(seed_interval) => {}
            // Catalogue ou quota ont pu changer ce qui tenait avant du quota
            // dépassé (nouvelle éviction possible, quota relevé…) — un
            // simple tic d'intervalle, lui, ne change rien à lui seul : on ne
            // vide `quota_blocked` que sur ces deux branches, pas sur le
            // sleep (évite de re-fetcher-puis-annuler la même publication
            // doomed à chaque tic).
            _ = catalog_events.recv() => {
                state.quota_blocked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            }
            _ = seed_wake.recv() => {
                state.quota_blocked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            }
            Some((issuer, manifest_cid)) = seed_now.recv() => {
                seed_watched_publication(&state, issuer, manifest_cid).await;
            }
        }
    }
}

/// Indexe une publication **regardée** hors abonnement, à la complétion de sa
/// session de lecture (spec persistance §3). Les blocs sont déjà locaux (la
/// session les a récupérés en `Seed`) : `seed_publication` n'y ajoute que la
/// comptabilité de quota — et l'éviction si le quota est déjà plein.
///
/// **Purge des orphelins** : si la publication n'est PAS entrée à l'index
/// (quota infranchissable, émetteur bloqué/banni entre-temps), ses blocs
/// resteraient au magasin hors de toute comptabilité. `seed_publication` ne
/// nettoie que ce qu'elle a elle-même récupéré ; ici les blocs viennent de la
/// SESSION, d'où la purge de secours ci-dessous.
async fn seed_watched_publication(state: &SeedLoopState, issuer: PeerId, manifest_cid: Cid) {
    // Segments capturés AVANT toute tentative, et c'est essentiel : quand
    // `seed_publication` abandonne en cours de boucle (quota franchi au
    // segment `i`, CID illisible, refus de modération), elle retire les blocs
    // qu'elle avait engagés — **manifeste compris**. Relire le manifeste
    // après coup ne rendrait donc plus rien, et les segments `i..n`, locaux
    // depuis la session et jamais touchés par ce rollback, resteraient au
    // magasin pour toujours : hors index, hors quota, jamais réannoncés.
    // Le manifeste est local par construction sur ce chemin (la session l'a
    // récupéré en `Seed`), la lecture ne coûte rien.
    let segment_cids: Vec<String> = state
        .blockstore
        .get(&manifest_cid)
        .ok()
        .and_then(|bytes| HlsManifest::from_json(&bytes).ok())
        .map(|m| m.segments.iter().map(|s| s.cid.clone()).collect())
        .unwrap_or_default();

    if let Err(e) = seed_publication(state, issuer, manifest_cid, true).await {
        tracing::debug!("indexation de la publication regardée {manifest_cid}: {e}");
    }
    // Épinglé = jamais évincé (invariant du lot c), même sans ligne d'index :
    // `pin_content` épingle un manifeste qu'il soit retenu ou non.
    let settled = {
        let idx = state
            .seed_index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let manifest = manifest_cid.to_string();
        idx.contains_manifest(&manifest) || idx.is_pinned(&manifest)
    };
    if settled {
        return;
    }
    // `remove_unshared_blocks` épargne ce qu'une publication encore indexée
    // référence, et retire le bloc du manifeste lui-même (déjà parti, le cas
    // échéant — la suppression est idempotente).
    remove_unshared_blocks(
        &state.blockstore,
        &state.seed_index,
        &[SeededPublication {
            manifest_cid: manifest_cid.to_string(),
            segment_cids,
            total_bytes: 0,
            order: 0,
        }],
    );
}

/// Tout ce qu'il faut pour réannoncer les racines et republier les feeds
/// **sans** détenir une poignée `Node`. Même raison d'être que
/// [`SeedLoopState`] et [`ModerationState`] : une tâche de fond qui clonerait
/// un `Node` retiendrait son `cmd_tx` fort et la boucle d'évènements ne
/// s'arrêterait jamais (voir le commentaire sur `Node::alive`). `Node` en
/// fabrique un à la demande (`Node::maintenance_state`) et les méthodes
/// publiques [`Node::reprovide_all`]/[`Node::republish_known_feeds`] délèguent
/// ici : la boucle de fond et l'appel manuel exécutent le même code.
struct MaintenanceState {
    cmd_tx: mpsc::Sender<Command>,
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    catalog: Arc<Mutex<Catalog>>,
    subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
    seed_index: Arc<Mutex<SeedIndex>>,
    blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
    denylist_issuers: Arc<Mutex<BTreeSet<PeerId>>>,
    peer_id: PeerId,
}

/// Corps de [`Node::reprovide_all`] — voir sa doc pour le comportement.
async fn reprovide_all_inner(state: &MaintenanceState) -> CoreResult<usize> {
    let segments = state
        .seed_index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .all_segment_cids();
    let mut count = 0usize;
    for cid in state.blockstore.list()? {
        if segments.contains(&cid.to_string()) {
            continue;
        }
        // Best-effort racine par racine : un `provide` en échec (store plein,
        // `MaxProvidedKeys`, swarm arrêté) ne doit pas annuler la réannonce de
        // toutes les racines suivantes. Le compteur rendu est donc celui des
        // racines RÉELLEMENT annoncées.
        match provide_inner(&state.cmd_tx, &state.moderation, cid).await {
            Ok(()) => count += 1,
            // Un bloc modéré resté au magasin n'est jamais annoncé — c'est le
            // comportement attendu, pas une panne : `debug!` pour ne pas
            // répéter un `warn!` à chaque passe horaire.
            Err(CoreError::Moderated(m)) => {
                tracing::debug!("maintenance : {cid} non réannoncé (modéré : {m})")
            }
            Err(e) => tracing::warn!("maintenance : réannonce de {cid} échouée: {e}"),
        }
    }
    Ok(count)
}

/// Corps de [`Node::republish_known_feeds`] — voir sa doc pour le comportement.
async fn republish_known_feeds_inner(state: &MaintenanceState) -> CoreResult<usize> {
    let subs: BTreeSet<PeerId> = state
        .subscriptions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let to_republish: Vec<(PeerId, Vec<u8>)> = {
        let catalog = state
            .catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        catalog
            .issuers()
            .filter(|issuer| **issuer == state.peer_id || subs.contains(*issuer))
            .filter(|issuer| {
                !is_key_blocked_inner(&state.moderation, &state.blocked_channels, issuer)
            })
            .filter_map(|issuer| {
                let data = catalog.feed_for(issuer)?.to_json().ok()?.into_bytes();
                Some((*issuer, data))
            })
            .collect()
    };

    let mut count = 0usize;
    for (issuer, data) in to_republish {
        let (tx, _rx) = oneshot::channel();
        // Même best-effort que `reprovide_all_inner` : un envoi refusé (boucle
        // d'évènements arrêtée) n'interrompt pas la passe et ne se compte pas.
        if state
            .cmd_tx
            .send(Command::PutRecord {
                key: feed_record_key(&issuer),
                value: data,
                tx,
            })
            .await
            .is_ok()
        {
            count += 1;
        }
    }

    // Denylists : même problème de durabilité que les feeds (le record
    // Kademlia d'un éditeur hors ligne s'éteint à son TTL), même remède —
    // chaque nœud qui suit un éditeur reprovisionne sa liste. Seules les
    // listes en cache d'un éditeur ENCORE souscrit sont republiées : un
    // cache orphelin ne doit pas être réinjecté dans le réseau.
    let subscribed_editors: BTreeSet<PeerId> = state
        .denylist_issuers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for list in crate::moderation::load_cached_lists(state.blockstore.root()) {
        let Ok(issuer) = list.issuer_peer_id() else {
            continue;
        };
        if !subscribed_editors.contains(&issuer) {
            continue;
        }
        let Ok(value) = serde_json::to_vec(&list) else {
            continue;
        };
        let (tx, _rx) = oneshot::channel();
        if state
            .cmd_tx
            .send(Command::PutRecord {
                key: denylist_record_key(&issuer),
                value,
                tx,
            })
            .await
            .is_ok()
        {
            count += 1;
        }
    }
    Ok(count)
}

/// Boucle de maintenance réseau du nœud : réannonce des racines détenues
/// ([`reprovide_all_inner`]) puis republication des feeds et denylists connus
/// ([`republish_known_feeds_inner`]), toutes les `reprovide_interval`.
///
/// Démarrée par le premier [`Node::listen`] réussi, jamais à la construction.
/// Comme `follow_loop` et `seed_loop` : la toute première passe a lieu AVANT
/// toute attente (rattrapage au démarrage — le store de providers Kademlia est
/// volatile, donc au redémarrage plus rien n'est annoncé tant qu'on n'a pas
/// republié), et la boucle ne tient qu'un [`Weak`] marqueur de vivacité,
/// jamais un `Node` fort qui empêcherait la boucle d'évènements de s'arrêter.
///
/// **Aucune passe sans pair connecté.** Tous les porteurs réels appellent
/// `listen` AVANT de joindre le réseau (le démon compose ses `--bootstrap`
/// ensuite, les fronts font `openNode → listen → connect`) : une passe lancée
/// tout de suite trouverait une table de routage vide, stockerait ses provider
/// records localement sans que rien n'atteigne le réseau, et journaliserait un
/// succès mensonger — le vrai rattrapage n'aurait lieu qu'à la passe suivante,
/// une heure plus tard. La boucle attend donc un premier pair par courtes
/// tentatives ; la première passe réelle a lieu dès que le nœud a sa première
/// connexion (bootstrap, mDNS ou connexion manuelle).
///
/// Best-effort : l'échec d'une passe (réseau indisponible) est seulement
/// tracé — la passe suivante réessaiera. Les succès sont tracés en `info!` :
/// pour `champinium-seed`, démon sans interface, le journal est la SEULE façon
/// de constater que la maintenance tourne encore.
async fn maintenance_loop(alive: Weak<()>, state: MaintenanceState, reprovide_interval: Duration) {
    loop {
        if alive.upgrade().is_none() {
            return;
        }
        // Un `cmd_tx` mort (boucle d'évènements arrêtée) rend 0 : on retombe
        // sur l'attente courte, et le `upgrade()` du tour suivant sort.
        let peers = {
            let (tx, rx) = oneshot::channel();
            match state.cmd_tx.send(Command::ConnectedPeers { tx }).await {
                Ok(()) => rx.await.unwrap_or(0),
                Err(_) => 0,
            }
        };
        if peers == 0 {
            tracing::debug!("maintenance : aucun pair connecté, nouvel essai dans 2 s");
            if !sleep_while_alive(&alive, MAINTENANCE_PEER_RETRY).await {
                return;
            }
            continue;
        }
        match reprovide_all_inner(&state).await {
            Ok(n) => tracing::info!("maintenance : {n} racine(s) réannoncée(s)"),
            Err(e) => tracing::warn!("maintenance : réannonce des racines échouée: {e}"),
        }
        match republish_known_feeds_inner(&state).await {
            Ok(n) => tracing::info!("maintenance : {n} record(s) republié(s)"),
            Err(e) => tracing::warn!("maintenance : republication échouée: {e}"),
        }
        if !sleep_while_alive(&alive, reprovide_interval).await {
            return;
        }
    }
}

/// Granularité de [`sleep_while_alive`] : un nœud tombé est constaté au pire
/// une seconde plus tard.
const ALIVE_CHECK_GRANULARITY: Duration = Duration::from_secs(1);

/// Attend `total` en re-vérifiant la vivacité toutes les
/// [`ALIVE_CHECK_GRANULARITY`] ; renvoie `false` dès que la dernière poignée
/// `Node` est tombée (l'appelant doit alors sortir de sa boucle).
///
/// Un `sleep(total)` nu suffirait à la correction, mais pas à la promptitude
/// de l'arrêt : la boucle détient un `cmd_tx` fort, et la boucle d'évènements
/// ne s'arrête que quand tous les émetteurs sont tombés. Avec une attente nue,
/// le swarm, ses sockets d'écoute et le blockstore d'un nœud abandonné
/// survivraient jusqu'à une heure ([`REPROVIDE_INTERVAL`]).
async fn sleep_while_alive(alive: &Weak<()>, total: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + total;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return alive.upgrade().is_some();
        }
        tokio::time::sleep((deadline - now).min(ALIVE_CHECK_GRANULARITY)).await;
        if alive.upgrade().is_none() {
            return false;
        }
    }
}

/// Préfixe des clés DHT de feeds.
const FEED_KEY_PREFIX: &[u8] = b"/champinium/feed/";

/// Préfixe des clés DHT de denylists (spec 2026-09-06) : une liste de
/// modération signée est distribuée comme un feed — un record par éditeur.
const DENYLIST_KEY_PREFIX: &[u8] = b"/champinium/denylist/";

/// Préfixe des clés de fournisseurs de tags.
const TAG_KEY_PREFIX: &[u8] = b"/champinium/tag/";

/// Nombre max de tags distincts annoncés par publication (anti-abus : chaque
/// annonce est une requête DHT).
const MAX_PROVIDED_TAGS: usize = 64;

/// Clé de fournisseur d'un tag : `/champinium/tag/<tag normalisé>`.
fn tag_provider_key(tag: &str) -> RecordKey {
    let mut key = TAG_KEY_PREFIX.to_vec();
    key.extend_from_slice(tag.as_bytes());
    RecordKey::new(&key)
}

/// Clé DHT du feed d'un créateur : `/champinium/feed/<peerid>`.
fn feed_record_key(peer: &PeerId) -> RecordKey {
    let mut key = FEED_KEY_PREFIX.to_vec();
    key.extend_from_slice(&peer.to_bytes());
    RecordKey::new(&key)
}

/// Clé DHT de la denylist d'un éditeur : `/champinium/denylist/<peerid>`.
fn denylist_record_key(peer: &PeerId) -> RecordKey {
    let mut key = DENYLIST_KEY_PREFIX.to_vec();
    key.extend_from_slice(&peer.to_bytes());
    RecordKey::new(&key)
}

/// Valide un record DHT entrant de **denylist** avant stockage : clé
/// `/champinium/denylist/<peerid>`, valeur = liste v3 signée dont l'éditeur
/// correspond au `<peerid>` de la clé. Un tiers ne peut donc pas écraser la
/// liste d'un éditeur (même garantie que pour un feed), ni faire stocker une
/// liste géante : la taille est bornée par [`crate::moderation::MAX_DENYLIST_SIZE`]
/// avant tout parsing. Renvoie la liste parsée pour que l'appelant puisse en
/// comparer le `seq` avec ce qui est déjà stocké (finding I1, revue finale
/// 2026-09-06) sans reparser.
fn parse_valid_denylist_record(record: &kad::Record) -> Option<Denylist> {
    let peer_bytes = record.key.as_ref().strip_prefix(DENYLIST_KEY_PREFIX)?;
    let expected_issuer = PeerId::from_bytes(peer_bytes).ok()?;
    if record.value.len() > crate::moderation::MAX_DENYLIST_SIZE {
        return None;
    }
    let text = std::str::from_utf8(&record.value).ok()?;
    let list = Denylist::from_json(text).ok()?;
    if list.verify().is_ok() && list.issuer_peer_id().ok() == Some(expected_issuer) {
        Some(list)
    } else {
        None
    }
}

/// Décide si un record de denylist entrant, déjà validé (signature + liaison
/// clé↔émetteur), doit remplacer la version actuellement stockée pour cet
/// éditeur. Un `seq` strictement inférieur au `seq` stocké est un
/// **rejeu d'une version antérieure** (authentique mais périmée, possiblement
/// plus permissive) et doit être refusé (finding I1) — un `seq` égal est
/// accepté (idempotent), un `seq` supérieur toujours accepté. Absence de
/// version stockée → toujours accepté (premier record pour cette clé).
fn should_store_denylist_record(incoming: &Denylist, stored: Option<&Denylist>) -> bool {
    match stored {
        Some(stored) => incoming.seq >= stored.seq,
        None => true,
    }
}

/// True if storing `record` keeps the store within `budget` bytes. The version it replaces, if
/// any, does not count.
fn fits_dht_budget(store: &MemoryStore, record: &kad::Record, budget: usize) -> bool {
    let others: usize = store
        .records()
        .filter(|r| r.key != record.key)
        .map(|r| r.value.len())
        .sum();
    others.saturating_add(record.value.len()) <= budget
}

/// Valide un record DHT entrant avant stockage : la clé doit être une clé de
/// feed, la valeur un feed signé dont l'émetteur correspond au `<peerid>` de la
/// clé. Les records applicatifs sont **deux** : les feeds (ici) et les
/// denylists ([`is_valid_denylist_record`]) — toute autre clé est refusée.
fn is_valid_feed_record(record: &kad::Record) -> bool {
    let Some(peer_bytes) = record.key.as_ref().strip_prefix(FEED_KEY_PREFIX) else {
        return false;
    };
    let Ok(expected_issuer) = PeerId::from_bytes(peer_bytes) else {
        return false;
    };
    let Ok(feed) = Feed::from_json(&record.value) else {
        return false;
    };
    feed.verify().is_ok() && feed.issuer_peer_id().ok() == Some(expected_issuer)
}

/// Sépare une multiaddr terminée par `/p2p/<peerid>` en `(PeerId, addr de base)`.
pub fn split_peer_id(mut addr: Multiaddr) -> CoreResult<(PeerId, Multiaddr)> {
    match addr.pop() {
        Some(libp2p::multiaddr::Protocol::P2p(peer)) => Ok((peer, addr)),
        _ => Err(CoreError::Network(
            "adresse sans composant /p2p/<peerid>".into(),
        )),
    }
}

fn build_swarm(keypair: Keypair, mdns_enabled: bool) -> CoreResult<Swarm<Behaviour>> {
    let swarm = libp2p::SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )
        .map_err(|e| CoreError::Network(e.to_string()))?
        .with_dns()
        .map_err(|e| CoreError::Network(e.to_string()))?
        .with_relay_client(noise::Config::new, yamux::Config::default)
        .map_err(|e| CoreError::Network(e.to_string()))?
        .with_behaviour(|key, relay_client| {
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Behaviour::new(
                key,
                relay_client,
                mdns_enabled,
            ))
        })
        .map_err(|e| CoreError::Network(e.to_string()))?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
        .build();
    Ok(swarm)
}

struct EventLoop {
    swarm: Swarm<Behaviour>,
    blockstore: Blockstore,
    moderation: Arc<RwLock<Moderation>>,
    catalog: Arc<Mutex<Catalog>>,
    catalog_events: tokio::sync::broadcast::Sender<()>,
    reports: Arc<Mutex<ReportBook>>,
    subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
    /// Voir la doc du champ `Node::blocked_channels`.
    blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
    feeds_topic: gossipsub::IdentTopic,
    reports_topic: gossipsub::IdentTopic,
    cmd_rx: mpsc::Receiver<Command>,
    pending_listen:
        HashMap<libp2p::core::transport::ListenerId, oneshot::Sender<CoreResult<Multiaddr>>>,
    pending_provide: HashMap<QueryId, oneshot::Sender<CoreResult<()>>>,
    pending_get_providers: HashMap<QueryId, (oneshot::Sender<HashSet<PeerId>>, HashSet<PeerId>)>,
    pending_request: HashMap<OutboundRequestId, oneshot::Sender<CoreResult<Vec<u8>>>>,
    pending_put_record: HashMap<QueryId, oneshot::Sender<CoreResult<()>>>,
    pending_get_record: HashMap<QueryId, PendingGetRecord>,
}

/// Émetteur de résultat + valeurs accumulées pour une requête GET de record DHT.
type PendingGetRecord = (oneshot::Sender<Vec<Vec<u8>>>, Vec<Vec<u8>>);

impl EventLoop {
    #[allow(clippy::too_many_arguments)]
    fn new(
        swarm: Swarm<Behaviour>,
        blockstore: Blockstore,
        moderation: Arc<RwLock<Moderation>>,
        catalog: Arc<Mutex<Catalog>>,
        catalog_events: tokio::sync::broadcast::Sender<()>,
        reports: Arc<Mutex<ReportBook>>,
        subscriptions: Arc<Mutex<BTreeSet<PeerId>>>,
        blocked_channels: Arc<Mutex<BTreeSet<PeerId>>>,
        feeds_topic: gossipsub::IdentTopic,
        reports_topic: gossipsub::IdentTopic,
        cmd_rx: mpsc::Receiver<Command>,
    ) -> Self {
        Self {
            swarm,
            blockstore,
            moderation,
            catalog,
            catalog_events,
            reports,
            subscriptions,
            blocked_channels,
            feeds_topic,
            reports_topic,
            cmd_rx,
            pending_listen: HashMap::new(),
            pending_provide: HashMap::new(),
            pending_get_providers: HashMap::new(),
            pending_request: HashMap::new(),
            pending_put_record: HashMap::new(),
            pending_get_record: HashMap::new(),
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(cmd) => self.handle_command(cmd),
                    None => break, // toutes les poignées Node sont tombées
                },
                event = self.swarm.select_next_some() => self.handle_event(event),
            }
        }
    }

    fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::Listen { addr, tx } => match self.swarm.listen_on(addr) {
                // Corréler par ListenerId : un `listen_on` sur 0.0.0.0 émet
                // plusieurs NewListenAddr (une par interface) et deux `listen`
                // concurrents ne doivent pas croiser leurs réponses.
                Ok(listener_id) => {
                    self.pending_listen.insert(listener_id, tx);
                }
                Err(e) => {
                    let _ = tx.send(Err(CoreError::Network(e.to_string())));
                }
            },
            Command::Dial { addr, tx } => {
                let res = self
                    .swarm
                    .dial(addr)
                    .map_err(|e| CoreError::Network(e.to_string()));
                let _ = tx.send(res);
            }
            Command::AddAddress { peer, addr } => {
                self.swarm.behaviour_mut().kademlia.add_address(&peer, addr);
            }
            Command::Bootstrap { tx } => {
                let res = match self.swarm.behaviour_mut().kademlia.bootstrap() {
                    Ok(_) => Ok(()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send(res);
            }
            Command::ConnectedPeers { tx } => {
                let _ = tx.send(self.swarm.connected_peers().count());
            }
            Command::Provide { key, tx } => {
                match self.swarm.behaviour_mut().kademlia.start_providing(key) {
                    Ok(qid) => {
                        self.pending_provide.insert(qid, tx);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(CoreError::Network(e.to_string())));
                    }
                }
            }
            Command::GetProviders { key, tx } => {
                let qid = self.swarm.behaviour_mut().kademlia.get_providers(key);
                self.pending_get_providers.insert(qid, (tx, HashSet::new()));
            }
            Command::RequestBlock { peer, cid, tx } => {
                let rid = self
                    .swarm
                    .behaviour_mut()
                    .blocks
                    .send_request(&peer, BlockRequest(cid.to_bytes()));
                self.pending_request.insert(rid, tx);
            }
            Command::ListenAddrs { tx } => {
                let _ = tx.send(self.swarm.listeners().cloned().collect());
            }
            Command::PublishFeed { data, tx } => {
                let res = match self
                    .swarm
                    .behaviour_mut()
                    .gossipsub
                    .publish(self.feeds_topic.clone(), data)
                {
                    Ok(_) => Ok(()),
                    // Pas encore de pairs dans le mesh : pas une erreur fatale, le
                    // feed reste dans le catalogue local et sera rediffusé.
                    Err(gossipsub::PublishError::NoPeersSubscribedToTopic) => Ok(()),
                    Err(e) => Err(CoreError::Network(format!("gossipsub publish: {e}"))),
                };
                let _ = tx.send(res);
            }
            Command::PutRecord { key, value, tx } => {
                let record = kad::Record::new(key, value);
                match self
                    .swarm
                    .behaviour_mut()
                    .kademlia
                    .put_record(record, kad::Quorum::One)
                {
                    Ok(qid) => {
                        self.pending_put_record.insert(qid, tx);
                    }
                    Err(e) => {
                        let _ = tx.send(Err(CoreError::Network(e.to_string())));
                    }
                }
            }
            Command::GetRecord { key, tx } => {
                let qid = self.swarm.behaviour_mut().kademlia.get_record(key);
                self.pending_get_record.insert(qid, (tx, Vec::new()));
            }
            Command::PeerScore { peer, tx } => {
                let _ = tx.send(self.swarm.behaviour().gossipsub.peer_score(&peer));
            }
            Command::PublishReport { data, tx } => {
                let res = match self
                    .swarm
                    .behaviour_mut()
                    .gossipsub
                    .publish(self.reports_topic.clone(), data)
                {
                    Ok(_) => Ok(()),
                    // Personne n'écoute encore : le signalement est best-effort.
                    Err(gossipsub::PublishError::NoPeersSubscribedToTopic) => Ok(()),
                    Err(e) => Err(CoreError::Network(format!("gossipsub publish: {e}"))),
                };
                let _ = tx.send(res);
            }
            Command::StopProviding { key } => {
                self.swarm.behaviour_mut().kademlia.stop_providing(&key);
            }
        }
    }

    fn handle_event(&mut self, event: SwarmEvent<BehaviourEvent>) {
        match event {
            SwarmEvent::NewListenAddr {
                listener_id,
                address,
            } => {
                // Répond au premier NewListenAddr de ce listener (les suivants,
                // autres interfaces, n'ont plus d'attente à satisfaire).
                if let Some(tx) = self.pending_listen.remove(&listener_id) {
                    let _ = tx.send(Ok(address));
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
                peer_id,
                info,
                ..
            })) => {
                // Peuple la table de routage avec les adresses annoncées par le pair.
                for addr in info.listen_addrs {
                    self.swarm
                        .behaviour_mut()
                        .kademlia
                        .add_address(&peer_id, addr);
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Kademlia(
                kad::Event::OutboundQueryProgressed {
                    id, result, step, ..
                },
            )) => self.handle_kad_result(id, result, step.last),
            SwarmEvent::Behaviour(BehaviourEvent::Kademlia(kad::Event::InboundRequest {
                request,
            })) => self.handle_inbound_kad_request(request),
            SwarmEvent::Behaviour(BehaviourEvent::Blocks(request_response::Event::Message {
                message,
                ..
            })) => self.handle_block_message(message),
            SwarmEvent::Behaviour(BehaviourEvent::Blocks(
                request_response::Event::OutboundFailure {
                    request_id, error, ..
                },
            )) => {
                if let Some(tx) = self.pending_request.remove(&request_id) {
                    let _ = tx.send(Err(CoreError::Network(error.to_string())));
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Gossipsub(gossipsub::Event::Message {
                propagation_source,
                message_id,
                message,
            })) => {
                // Dispatch par topic : feeds (catalogue) ou signalements.
                if message.topic == self.reports_topic.hash() {
                    self.handle_report_message(&message_id, &propagation_source, &message.data);
                } else {
                    self.handle_feed_message(&message_id, &propagation_source, &message.data);
                }
            }
            SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Discovered(peers))) => {
                // Découverte locale (réseau physique) : peuple la table de
                // routage Kademlia ET tente un dial best-effort — sans lui,
                // un pair mDNS resterait connu mais jamais connecté tant
                // qu'aucune requête Kademlia ne le sollicite.
                for (peer, addr) in peers {
                    self.swarm
                        .behaviour_mut()
                        .kademlia
                        .add_address(&peer, addr.clone());
                    let opts = DialOpts::peer_id(peer)
                        .addresses(vec![addr])
                        .condition(PeerCondition::DisconnectedAndNotDialing)
                        .build();
                    let _ = self.swarm.dial(opts);
                }
            }
            // `Expired` : rien à faire — libp2p-mdns retire déjà l'entrée de
            // sa propre table interne, et une adresse Kademlia expirée sera
            // simplement ignorée si elle redevient injoignable.
            SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Expired(_))) => {}
            _ => {}
        }
    }

    /// Applique un rapport de signalement reçu (signature vérifiée) à l'agrégat
    /// local, puis rapporte le verdict à gossipsub (mêmes règles que les feeds :
    /// Accept si l'agrégat change, Ignore si sans effet — doublon, agrégat
    /// plein —, Reject si invalide → pénalise l'émetteur via le peer scoring).
    fn handle_report_message(
        &mut self,
        message_id: &gossipsub::MessageId,
        propagation_source: &PeerId,
        data: &[u8],
    ) {
        let acceptance = match Report::from_json(data).and_then(|r| r.verify().map(|()| r)) {
            Ok(report) => {
                let mut book = self
                    .reports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match book.apply(&report) {
                    Ok(true) => gossipsub::MessageAcceptance::Accept,
                    Ok(false) => gossipsub::MessageAcceptance::Ignore,
                    Err(e) => {
                        tracing::debug!("rapport rejeté: {e}");
                        gossipsub::MessageAcceptance::Reject
                    }
                }
            }
            Err(e) => {
                tracing::debug!("rapport invalide: {e}");
                gossipsub::MessageAcceptance::Reject
            }
        };
        self.swarm
            .behaviour_mut()
            .gossipsub
            .report_message_validation_result(message_id, propagation_source, acceptance);
    }

    /// Stores a record received from a peer, already validated by the caller, within
    /// [`MAX_DHT_STORE_BYTES`].
    fn store_inbound_record(&mut self, record: kad::Record) {
        let store = self.swarm.behaviour_mut().kademlia.store_mut();
        if !fits_dht_budget(store, &record, MAX_DHT_STORE_BYTES) {
            tracing::debug!("DHT record refused: store budget reached");
            return;
        }
        if let Err(e) = store.put(record) {
            tracing::debug!("record DHT refusé par le store: {e}");
        }
    }

    /// Stores DHT entrants (mode `StoreInserts::FilterBoth` : rien n'est stocké
    /// automatiquement). Seul un record applicatif **valide** est stocké — feed
    /// signé cohérent avec la clé `/champinium/feed/<peerid>`, ou denylist
    /// signée cohérente avec `/champinium/denylist/<peerid>` : un tiers ne peut
    /// donc écraser ni le record d'un créateur, ni la liste d'un éditeur de
    /// modération. Les provider records sont de simples annonces (le contenu
    /// est vérifié par CID au téléchargement) : acceptés.
    fn handle_inbound_kad_request(&mut self, request: kad::InboundRequest) {
        match request {
            kad::InboundRequest::PutRecord {
                record: Some(record),
                ..
            } => {
                if let Some(incoming) = parse_valid_denylist_record(&record) {
                    // Finding I1 (revue finale 2026-09-06) : sans cette
                    // comparaison, un rejeu d'une ANCIENNE liste authentique
                    // écraserait, chez les stockeurs de cette clé, une version
                    // plus récente et potentiellement plus restrictive — un
                    // nœud neuf (cache vide) qui la récupère ensuite verrait
                    // un ban de clé levé. Un `seq` égal reste accepté
                    // (idempotent).
                    let key = record.key.clone();
                    let stored = self
                        .swarm
                        .behaviour_mut()
                        .kademlia
                        .store_mut()
                        .get(&key)
                        .and_then(|r| parse_valid_denylist_record(&r));
                    if should_store_denylist_record(&incoming, stored.as_ref()) {
                        self.store_inbound_record(record);
                    } else {
                        tracing::debug!("record de denylist rétrogradé ignoré");
                    }
                } else if is_valid_feed_record(&record) {
                    self.store_inbound_record(record);
                } else {
                    tracing::debug!("record DHT invalide ignoré");
                }
            }
            kad::InboundRequest::AddProvider {
                record: Some(record),
            } => {
                if let Err(e) = self
                    .swarm
                    .behaviour_mut()
                    .kademlia
                    .store_mut()
                    .add_provider(record)
                {
                    tracing::debug!("provider record refusé par le store: {e}");
                }
            }
            _ => {}
        }
    }

    /// Applique un feed reçu en gossipsub au catalogue local (signature vérifiée
    /// dans `Catalog::apply`) puis rapporte le verdict à gossipsub
    /// (`validate_messages` est actif : sans rapport, rien n'est relayé) :
    /// - feed appliqué → **Accept** (relayé) ;
    /// - feed valide mais sans effet (seq déjà vu, catalogue plein) → **Ignore**
    ///   (pas relayé, pas pénalisé : c'est du retard, pas de la malveillance) ;
    /// - illisible ou signature invalide → **Reject** (pénalise l'émetteur via
    ///   le peer scoring).
    ///
    /// CHECKPOINT MODÉRATION (ingestion catalogue, finding M2) : un feed dont
    /// l'émetteur est une clé bloquée (denylist OU blocage local, tâche 3)
    /// n'entre JAMAIS au catalogue, même signature valide — vérifiée EN
    /// PREMIER (`feed.verify()`) pour ne jamais fonder ce check sur un
    /// `issuer_pubkey` non authentifié. Verdict **Reject** : le peer scoring
    /// gossipsub décourage déjà le relais de cette clé, pas besoin d'un
    /// rapport P2P par CID en plus (sobriété — le rapport existant reste
    /// déclenché par le checkpoint #2 sur les contenus, pas ici).
    ///
    /// Ne capture PLUS les CIDs listés par ce feed dans un registre dérivé
    /// (retiré, finding critique I2) : le contenu de ce feed n'est de toute
    /// façon jamais appliqué au catalogue, donc jamais atteignable via ce
    /// nœud — capturer ses CIDs pour les bloquer ailleurs aurait permis à la
    /// clé bannie de faire disparaître le contenu d'un tiers innocent
    /// simplement en le mentionnant dans son propre feed.
    fn handle_feed_message(
        &mut self,
        message_id: &gossipsub::MessageId,
        propagation_source: &PeerId,
        data: &[u8],
    ) {
        let acceptance = match Feed::from_json(data) {
            Ok(feed) => match feed.verify() {
                Ok(()) => match feed.issuer_peer_id() {
                    Ok(issuer)
                        if is_key_blocked_inner(
                            &self.moderation,
                            &self.blocked_channels,
                            &issuer,
                        ) =>
                    {
                        gossipsub::MessageAcceptance::Reject
                    }
                    Ok(_) => {
                        let subs: HashSet<PeerId> = self
                            .subscriptions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .iter()
                            .copied()
                            .collect();
                        match self
                            .catalog
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .apply(feed, &subs)
                        {
                            Ok(true) => {
                                let _ = self.catalog_events.send(());
                                gossipsub::MessageAcceptance::Accept
                            }
                            Ok(false) => gossipsub::MessageAcceptance::Ignore,
                            Err(e) => {
                                tracing::debug!("feed rejeté: {e}");
                                gossipsub::MessageAcceptance::Reject
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!("feed sans émetteur exploitable: {e}");
                        gossipsub::MessageAcceptance::Reject
                    }
                },
                Err(e) => {
                    tracing::debug!("feed invalide: {e}");
                    gossipsub::MessageAcceptance::Reject
                }
            },
            Err(e) => {
                tracing::debug!("feed illisible: {e}");
                gossipsub::MessageAcceptance::Reject
            }
        };
        self.swarm
            .behaviour_mut()
            .gossipsub
            .report_message_validation_result(message_id, propagation_source, acceptance);
    }

    fn handle_kad_result(&mut self, id: QueryId, result: QueryResult, last: bool) {
        match result {
            QueryResult::StartProviding(res) => {
                if let Some(tx) = self.pending_provide.remove(&id) {
                    let _ = tx.send(
                        res.map(|_| ())
                            .map_err(|e| CoreError::Network(e.to_string())),
                    );
                }
            }
            QueryResult::GetProviders(res) => {
                if let Ok(GetProvidersOk::FoundProviders { providers, .. }) = &res {
                    if let Some((_, acc)) = self.pending_get_providers.get_mut(&id) {
                        acc.extend(providers.iter().copied());
                    }
                }
                if last {
                    if let Some((tx, acc)) = self.pending_get_providers.remove(&id) {
                        let _ = tx.send(acc);
                    }
                }
            }
            QueryResult::PutRecord(res) => {
                if let Some(tx) = self.pending_put_record.remove(&id) {
                    let _ = tx.send(
                        res.map(|_| ())
                            .map_err(|e| CoreError::Network(e.to_string())),
                    );
                }
            }
            QueryResult::GetRecord(res) => {
                if let Ok(GetRecordOk::FoundRecord(peer_record)) = &res {
                    if let Some((_, acc)) = self.pending_get_record.get_mut(&id) {
                        acc.push(peer_record.record.value.clone());
                    }
                }
                if last {
                    if let Some((tx, acc)) = self.pending_get_record.remove(&id) {
                        let _ = tx.send(acc);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_block_message(
        &mut self,
        message: request_response::Message<BlockRequest, BlockResponse>,
    ) {
        match message {
            request_response::Message::Request {
                request, channel, ..
            } => {
                // CHECKPOINT MODÉRATION : ne jamais servir un contenu matché
                // par denylist CID directe (`is_blocked`). Plus de check
                // dérivé "clé bloquée" ici (retiré, finding critique I2) — un
                // CID individuel n'est bloqué que s'il figure explicitement
                // dans une denylist ; une clé bannie n'a de toute façon
                // aucune influence sur ce que ce nœud sert par ailleurs.
                let blocked = self
                    .moderation
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let data = Cid::try_from(request.0.as_slice()).ok().and_then(|cid| {
                    if blocked.is_blocked(&cid) {
                        None
                    } else {
                        self.blockstore.get(&cid).ok()
                    }
                });
                let _ = self
                    .swarm
                    .behaviour_mut()
                    .blocks
                    .send_response(channel, BlockResponse(data));
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                if let Some(tx) = self.pending_request.remove(&request_id) {
                    let res = match response.0 {
                        Some(bytes) => Ok(bytes),
                        None => Err(CoreError::BlockNotFound("réponse vide".into())),
                    };
                    let _ = tx.send(res);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockstore::Blockstore;
    use crate::content::cid_for;

    /// The byte budget bounds the whole store, and replacing a record only counts its new size:
    /// a full store must still accept the next version of a list it already holds.
    #[test]
    fn dht_budget_counts_the_other_records_only() {
        let mut store = MemoryStore::new(PeerId::random());
        let record = |key: &[u8], len: usize| kad::Record::new(key.to_vec(), vec![0u8; len]);
        store.put(record(b"a", 60)).unwrap();
        store.put(record(b"b", 30)).unwrap();

        assert!(fits_dht_budget(&store, &record(b"c", 10), 100));
        assert!(!fits_dht_budget(&store, &record(b"c", 11), 100));
        assert!(fits_dht_budget(&store, &record(b"a", 70), 100));
        assert!(!fits_dht_budget(&store, &record(b"a", 71), 100));
    }

    /// La DHT Champinium ne doit PAS parler `/ipfs/kad/1.0.0` (le protocole par
    /// défaut de libp2p-kad) : rejoindre la DHT IPFS publique par accident
    /// exposerait nos records à n'importe quel nœud kubo. Voir ADR 0012.
    #[test]
    fn kademlia_uses_champinium_protocol() {
        let key = Keypair::generate_ed25519();
        let swarm = build_swarm(key, false).expect("build_swarm");
        let names: Vec<String> = swarm
            .behaviour()
            .kademlia
            .protocol_names()
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(names, vec![KAD_PROTOCOL.to_string()]);
    }

    #[test]
    fn compiled_bootstraps_parse_and_ignore_invalid_lines() {
        // Le fichier livré est vide (aucun bootstrap public) : aucune entrée.
        assert!(compiled_bootstraps().is_empty());
        assert_eq!(parse_bootstrap_lines("# c\n\n/ip4/1.2.3.4/tcp/4101/p2p/12D3KooWJtMRdnYaZgSyi3KTLaa5DN6mCAcpfwaTXgD1PHo997ej\nnimporte quoi\n").len(), 1);
    }

    /// `.bootstraps` sur disque n'est pas plus digne de confiance que le
    /// fichier compilé : une entrée sans `/p2p/`, ou tout simplement
    /// inanalysable, est ignorée (journalisée), et un fichier hors-borne est
    /// tronqué à `MAX_BOOTSTRAPS` plutôt que dialer un nombre non borné
    /// d'adresses à chaque démarrage.
    #[test]
    fn load_bootstraps_filters_invalid_and_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let blockstore = Blockstore::open(dir.path().join("blocks")).unwrap();

        let valid =
            "/ip4/1.2.3.4/tcp/4101/p2p/12D3KooWJtMRdnYaZgSyi3KTLaa5DN6mCAcpfwaTXgD1PHo997ej";
        let without_peer_id = "/ip4/5.6.7.8/tcp/4101";
        let unparsable = "nimporte quoi";
        let json = serde_json::to_string(&vec![valid, without_peer_id, unparsable]).unwrap();
        std::fs::write(bootstraps_path(&blockstore), json).unwrap();
        let loaded = load_bootstraps(&blockstore);
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains(&valid.parse::<Multiaddr>().unwrap()));

        // 70 entrées valides mais distinctes (port différent par entrée pour
        // que le `BTreeSet` ne les déduplique pas) → tronqué à MAX_BOOTSTRAPS.
        let many: Vec<String> = (0..70)
            .map(|i| {
                format!(
                    "/ip4/1.2.3.4/tcp/{}/p2p/12D3KooWJtMRdnYaZgSyi3KTLaa5DN6mCAcpfwaTXgD1PHo997ej",
                    5000 + i
                )
            })
            .collect();
        let json = serde_json::to_string(&many).unwrap();
        std::fs::write(bootstraps_path(&blockstore), json).unwrap();
        assert_eq!(load_bootstraps(&blockstore).len(), MAX_BOOTSTRAPS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_bootstrap_requires_peer_id_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(node
            .add_bootstrap("/ip4/127.0.0.1/tcp/4101".parse().unwrap())
            .await
            .is_err());
        let addr: Multiaddr =
            "/ip4/127.0.0.1/tcp/4101/p2p/12D3KooWJtMRdnYaZgSyi3KTLaa5DN6mCAcpfwaTXgD1PHo997ej"
                .parse()
                .unwrap();
        node.add_bootstrap(addr.clone()).await.unwrap();
        assert!(node.bootstraps().contains(&addr));
        drop(node);
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(
            node.bootstraps().contains(&addr),
            "persisté dans .bootstraps"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bootstrap_joins_peer_and_populates_routing_table() {
        let dir = tempfile::tempdir().unwrap();
        let b = Node::open_isolated(&dir.path().join("b")).await.unwrap();
        let addr_b = b
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        let cid = b.add(b"bloc de b").await.unwrap();
        let a = Node::open_isolated(&dir.path().join("a")).await.unwrap();
        a.listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        let full: Multiaddr = format!("{addr_b}/p2p/{}", b.peer_id()).parse().unwrap();
        a.add_bootstrap(full).await.unwrap();
        assert_eq!(a.bootstrap().await.unwrap(), 1);
        // Sans aucun `connect` manuel : la table de routage connaît B.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if a.connected_peers().await.unwrap() >= 1
                    && a.get_providers(cid)
                        .await
                        .map(|p| p.contains(&b.peer_id()))
                        .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("A doit joindre B par bootstrap");
    }

    /// Sans démon `champinium-seed` : un nœud qui redémarre et écoute
    /// réannonce tout seul les racines qu'il détient. C'est la maintenance
    /// intégrée au nœud (`maintenance_loop`, démarrée par `listen`, première
    /// passe dès qu'un premier pair est connecté) — avant elle, un
    /// utilisateur sans démon voyait son contenu disparaître de la DHT à
    /// chaque redémarrage. Joué à l'intervalle de PRODUCTION : c'est la
    /// première passe qui doit suffire, pas une passe ultérieure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn maintenance_reprovides_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let a = Node::open_isolated(&dir.path().join("a")).await.unwrap();
        let a_addr = a
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        let cid = a.add(b"maintenance-block").await.unwrap();

        // B récupère le bloc en politique Seed (il en devient détenteur), puis
        // les deux poignées tombent et B repart d'un blockstore froid.
        let b_dir = dir.path().join("b");
        let b = Node::open_isolated(&b_dir).await.unwrap();
        b.listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        let a_full: Multiaddr = format!("{a_addr}/p2p/{}", a.peer_id()).parse().unwrap();
        b.connect(a_full).await.unwrap();
        // Attente de convergence (jamais un sleep fixe seul) : la table de
        // routage de B doit connaître A avant que la requête de fournisseurs
        // puisse aboutir.
        let seeded = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(bytes) = b.get_with(cid, StorePolicy::Seed).await {
                    return bytes;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("B doit récupérer le bloc depuis A");
        assert_eq!(seeded, b"maintenance-block");
        // Ce qui rend l'assertion finale concluante n'est PAS l'extinction des
        // swarms de A et B (lâcher les poignées ne les arrête pas
        // immédiatement) mais l'ISOLEMENT DE ROUTAGE : C ne connaîtra que le B
        // redémarré, lequel repart d'une table de routage vide (`connect` ne
        // persiste pas de bootstrap) et ne peut donc relayer aucun provider
        // record hérité de A. Et l'assertion vise le PeerId de B, que seul B
        // peut annoncer.
        drop(b);
        drop(a);
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Redémarrage de B avec l'intervalle de maintenance de PRODUCTION
        // (`REPROVIDE_INTERVAL` = 1 h) : ce que ce test doit prouver, c'est
        // que la PREMIÈRE passe suffit. Un intervalle court le ferait passer
        // sur une passe ultérieure et masquerait exactement la régression
        // visée (une première passe lancée avant toute connexion, sur une
        // table de routage vide, dont rien n'atteint le réseau). Aucun appel
        // manuel à `reprovide_all` : seuls `listen` puis l'arrivée d'un
        // premier pair doivent suffire.
        let keypair = crate::identity::load_or_generate(b_dir.join("node.key")).unwrap();
        let blockstore = Blockstore::open(b_dir.join("blocks")).unwrap();
        let b = Node::with_moderation_and_intervals(
            keypair,
            blockstore,
            Moderation::empty(),
            FOLLOW_INTERVAL,
            SEED_INTERVAL,
            REPROVIDE_INTERVAL,
            None,
        )
        .await
        .unwrap();
        let b_addr = b
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();

        let c = Node::open_isolated(&dir.path().join("c")).await.unwrap();
        c.listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        // C se connecte à B : c'est CETTE connexion qui débloque la première
        // passe de maintenance de B (la boucle attend un pair, elle ne parle
        // pas dans le vide).
        let b_full: Multiaddr = format!("{b_addr}/p2p/{}", b.peer_id()).parse().unwrap();
        c.connect(b_full).await.unwrap();

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if c.get_providers(cid)
                    .await
                    .map(|p| p.contains(&b.peer_id()))
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("B doit réannoncer sans démon, dès son premier pair connecté");
        assert_eq!(c.get(cid).await.unwrap(), b"maintenance-block");
    }

    /// Un nœud ouvert mais qui n'écoute pas n'annonce rien : la maintenance
    /// n'est pas un effet de bord de la construction. Annoncer des racines
    /// depuis un nœud injoignable enverrait les pairs dans le vide.
    ///
    /// Vérifié sous sa forme OBSERVABLE (un pair connecté ne voit pas N comme
    /// fournisseur), pas seulement par le drapeau interne : un spawn ajouté
    /// ailleurs et qui oublierait de poser le drapeau passerait à travers la
    /// seule assertion de drapeau.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn maintenance_not_started_without_listen() {
        let dir = tempfile::tempdir().unwrap();

        // P écoute et sert de témoin : c'est lui qu'on interrogera.
        let p = Node::open_isolated(&dir.path().join("p")).await.unwrap();
        let p_addr = p
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();

        // N détient un bloc mais n'appelle JAMAIS `listen` — il compose
        // seulement vers P (une connexion sortante suffit à ce que la DHT de P
        // puisse recevoir une annonce, si N en émettait une).
        let n = Node::open_isolated(&dir.path().join("n")).await.unwrap();
        let cid = n.add(b"x").await.unwrap();
        let p_full: Multiaddr = format!("{p_addr}/p2p/{}", p.peer_id()).parse().unwrap();
        n.connect(p_full).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if p.connected_peers().await.unwrap_or(0) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("P doit voir la connexion entrante de N");

        // Laisse largement le temps à une éventuelle passe de maintenance de
        // s'exécuter et de se propager, puis constate l'absence d'annonce.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !p.get_providers(cid)
                .await
                .unwrap_or_default()
                .contains(&n.peer_id()),
            "un nœud qui n'écoute pas ne doit s'annoncer fournisseur de rien"
        );
        assert!(!n.maintenance_started_for_tests());
    }

    /// Le point de commit du seed ne retient une publication que si l'émetteur
    /// est toujours abonné ET non banni ; le ban prime sur l'abonnement (garde
    /// déterministe du TOCTOU purge/seed, non forçable en test d'intégration).
    #[test]
    fn seed_commit_requires_subscribed_and_not_banned() {
        assert!(seed_still_wanted(true, false), "abonné, non banni → commit");
        assert!(
            !seed_still_wanted(true, true),
            "abonné MAIS banni par denylist → jamais committé (le ban prime)"
        );
        assert!(
            !seed_still_wanted(false, false),
            "plus abonné (désabonnement / blocage local) → abandon"
        );
        assert!(
            !seed_still_wanted(false, true),
            "ni abonné ni autorisé → abandon"
        );
    }

    /// Un record de denylist n'est accepté au stockage que sous la clé de SON
    /// éditeur : sans cette liaison clé↔émetteur, n'importe qui pourrait
    /// écraser la liste d'un éditeur suivi par une liste qu'il signe lui-même
    /// (donc valide) — c'est-à-dire choisir la modération des autres.
    #[test]
    fn denylist_record_is_bound_to_its_issuer_key_and_size() {
        let issuer = Keypair::generate_ed25519();
        let list = Denylist::build_signed(
            "l",
            "2026-09-06T00:00:00Z",
            &issuer,
            1,
            &[cid_for(b"x")],
            &[],
        )
        .unwrap();
        let value = serde_json::to_vec(&list).unwrap();
        let issuer_peer = issuer.public().to_peer_id();
        let other_peer = Keypair::generate_ed25519().public().to_peer_id();

        assert!(
            parse_valid_denylist_record(&kad::Record::new(
                denylist_record_key(&issuer_peer),
                value.clone(),
            ))
            .is_some(),
            "liste signée sous la clé de son propre éditeur → acceptée"
        );
        assert!(
            parse_valid_denylist_record(&kad::Record::new(
                denylist_record_key(&other_peer),
                value.clone(),
            ))
            .is_none(),
            "la même liste sous la clé d'un AUTRE PeerId → refusée"
        );
        assert!(
            parse_valid_denylist_record(&kad::Record::new(
                denylist_record_key(&issuer_peer),
                vec![b'x'; crate::moderation::MAX_DENYLIST_SIZE + 1],
            ))
            .is_none(),
            "valeur au-delà de MAX_DENYLIST_SIZE → refusée avant tout parsing"
        );
        assert!(
            parse_valid_denylist_record(&kad::Record::new(feed_record_key(&issuer_peer), value,))
                .is_none(),
            "une liste sous une clé de feed n'est pas un record de denylist"
        );
    }

    /// Finding I1 (revue finale 2026-09-06) : un record de denylist entrant
    /// authentique mais de `seq` STRICTEMENT inférieur à celui déjà stocké
    /// pour cette clé doit être refusé — sinon un rejeu d'une ancienne liste
    /// authentique (récupérable dans la DHT) écraserait une version plus
    /// récente et potentiellement plus restrictive.
    #[test]
    fn denylist_record_downgrade_is_rejected() {
        let issuer = Keypair::generate_ed25519();
        let old =
            Denylist::build_signed("l", "2026-09-06T00:00:00Z", &issuer, 1, &[], &[]).unwrap();
        let new =
            Denylist::build_signed("l", "2026-09-06T00:01:00Z", &issuer, 2, &[], &[]).unwrap();

        assert!(
            should_store_denylist_record(&new, Some(&old)),
            "seq supérieur au stocké → accepté"
        );
        assert!(
            should_store_denylist_record(&new, Some(&new)),
            "seq égal au stocké → accepté (idempotent)"
        );
        assert!(
            !should_store_denylist_record(&old, Some(&new)),
            "seq strictement inférieur au stocké → REJETÉ (rétrogradation)"
        );
        assert!(
            should_store_denylist_record(&new, None),
            "aucune version stockée → toujours accepté"
        );
    }

    /// Les éditeurs de denylist souscrits survivent à un redémarrage, et
    /// l'éditeur PROJET est à la fois présent d'office et non retirable —
    /// c'est le garde-fou non désactivable d'AGENTS.md.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denylist_issuers_persist_and_project_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        let project = node
            .project_issuer()
            .expect("Node::open injecte l'éditeur projet");
        assert_eq!(node.denylist_issuers(), vec![project]);

        let other = Keypair::generate_ed25519().public().to_peer_id();
        node.subscribe_denylist_issuer(other).unwrap();
        assert!(
            node.unsubscribe_denylist_issuer(project).await.is_err(),
            "l'éditeur projet ne peut pas être retiré"
        );
        drop(node);

        let node = Node::open_isolated(dir.path()).await.unwrap();
        let issuers = node.denylist_issuers();
        assert_eq!(issuers.first(), Some(&project), "projet en tête");
        assert!(issuers.contains(&other), "souscription persistée");
        assert_eq!(issuers.len(), 2);

        node.unsubscribe_denylist_issuer(other).await.unwrap();
        assert_eq!(node.denylist_issuers(), vec![project]);
    }

    /// Bout en bout : une denylist signée publiée dans la DHT par un éditeur
    /// est récupérée, vérifiée et **appliquée** par un autre nœud — c'est le
    /// mécanisme qui permet de mettre à jour la modération sans release. Un
    /// second fetch du même record est périmé (`seq` égal) et ne réémet pas de
    /// tic : le cache et les abonnés ne bougent que sur un changement réel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denylist_published_to_dht_is_fetched_verified_and_applied() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = spawn_node(dir.path(), "dl_pub").await;
        let follower = spawn_node(dir.path(), "dl_fol").await;

        let addr = publisher
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        follower
            .add_address(publisher.peer_id(), addr.clone())
            .await
            .unwrap();
        follower.dial(addr).await.unwrap();

        let editor = Keypair::generate_ed25519();
        let editor_peer = editor.public().to_peer_id();
        let bad = cid_for(b"contenu banni par l'editeur");
        let list = Denylist::build_signed("liste", "2026-09-06T00:00:00Z", &editor, 3, &[bad], &[])
            .unwrap();

        let mut ticks = follower.subscribe_moderation();
        assert!(!follower.is_blocked(&bad), "rien de bloqué au départ");
        follower.subscribe_denylist_issuer(editor_peer).unwrap();

        let fetched = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                publisher.publish_denylist(&list).await.unwrap();
                if let Some(l) = follower.fetch_denylist(editor_peer).await.unwrap() {
                    break l;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("la liste publiée doit être découvrable dans la DHT");

        assert_eq!(fetched.seq, 3);
        assert!(
            follower.is_blocked(&bad),
            "la liste récupérée doit être appliquée au moteur"
        );
        let source = follower
            .denylist_source(&editor_peer)
            .expect("éditeur connu du moteur après application");
        assert_eq!((source.seq, source.entry_count), (3, 1));
        // Au moins un tic (souscription, puis application) ; on les draine
        // jusqu'au silence (300ms sans tic) plutôt qu'en une seule passe :
        // `subscribe_denylist_issuer` lance un fetch de fond qui court avec
        // la boucle ci-dessus, et son tic peut arriver APRÈS un `try_recv`
        // ponctuel, laissant un tic en attente au moment de l'assertion
        // « périmé = pas de tic » plus bas (flake I2, revue finale).
        let mut seen = 0usize;
        while let Ok(Ok(())) = tokio::time::timeout(Duration::from_millis(300), ticks.recv()).await
        {
            seen += 1;
        }
        assert!(seen >= 1, "un tic de modération est émis à l'application");
        assert!(
            crate::moderation::denylist_cache_dir(follower.blockstore().root())
                .join(format!("{editor_peer}.json"))
                .exists(),
            "la liste appliquée est mise en cache pour un démarrage hors ligne"
        );

        // Second fetch du même record : `seq` déjà connu → périmé, aucun tic.
        follower.fetch_denylist(editor_peer).await.unwrap();
        assert!(
            matches!(
                ticks.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "une liste périmée ne doit pas réveiller les abonnés"
        );
    }

    /// La liste d'un éditeur **non souscrit** est bien récupérée et vérifiée
    /// (prévisualisation), mais n'a AUCUN effet : ni moteur, ni cache disque,
    /// ni purge. Sans ce garde, un appel isolé infligerait une purge de blocs
    /// irréversible dont l'effet en mémoire s'évaporerait au redémarrage — le
    /// constructeur ne recharge que le cache des éditeurs souscrits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denylist_of_unsubscribed_editor_is_returned_but_never_applied() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = spawn_node(dir.path(), "dl_pub2").await;
        let follower = spawn_node(dir.path(), "dl_fol2").await;

        let addr = publisher
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        follower
            .add_address(publisher.peer_id(), addr.clone())
            .await
            .unwrap();
        follower.dial(addr).await.unwrap();

        let editor = Keypair::generate_ed25519();
        let editor_peer = editor.public().to_peer_id();
        let bad = cid_for(b"contenu d'un editeur non suivi");
        let list = Denylist::build_signed("liste", "2026-09-06T00:00:00Z", &editor, 1, &[bad], &[])
            .unwrap();
        assert!(
            !follower.denylist_issuers().contains(&editor_peer),
            "éditeur volontairement non souscrit"
        );

        let fetched = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                publisher.publish_denylist(&list).await.unwrap();
                if let Some(l) = follower.fetch_denylist(editor_peer).await.unwrap() {
                    break l;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("la liste doit être récupérable pour prévisualisation");

        assert_eq!(fetched.seq, 1, "la liste vérifiée est bien renvoyée");
        assert!(
            !follower.is_blocked(&bad),
            "aucun effet sur le moteur sans souscription"
        );
        assert!(
            follower.denylist_source(&editor_peer).is_none(),
            "l'éditeur non souscrit n'entre pas dans le moteur"
        );
        assert!(
            !crate::moderation::denylist_cache_dir(follower.blockstore().root())
                .join(format!("{editor_peer}.json"))
                .exists(),
            "aucune entrée de cache orpheline n'est écrite"
        );
    }

    async fn spawn_node(dir: &Path, name: &str) -> Node {
        let bs = Blockstore::open(dir.join(name)).unwrap();
        Node::new(Keypair::generate_ed25519(), bs).await.unwrap()
    }

    /// Un pair qui publie des feeds invalides sur le topic gossipsub doit voir
    /// son score chuter (peer scoring) : c'est la base de la réputation qui
    /// finit par graylister les inondeurs de feeds signés par des clés jetables.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_publishing_invalid_feeds_gets_negative_gossip_score() {
        let dir = tempfile::tempdir().unwrap();
        let honest = spawn_node(dir.path(), "honest").await;
        let malicious = spawn_node(dir.path(), "malicious").await;

        let addr = honest
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        malicious
            .add_address(honest.peer_id(), addr.clone())
            .await
            .unwrap();
        malicious.dial(addr).await.unwrap();

        // Le malveillant inonde le topic d'octets qui ne sont pas des feeds.
        // Chaque message rejeté par la validation applicative doit dégrader son
        // score chez le pair honnête.
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut i: u64 = 0;
            loop {
                i += 1;
                let (tx, rx) = oneshot::channel();
                malicious
                    .cmd_tx
                    .send(Command::PublishFeed {
                        data: format!("pas un feed {i}").into_bytes(),
                        tx,
                    })
                    .await
                    .unwrap();
                let _ = rx.await;
                if honest
                    .gossip_peer_score(malicious.peer_id())
                    .await
                    .unwrap()
                    .is_some_and(|s| s < 0.0)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le score du pair malveillant doit devenir négatif");
    }

    /// Agrégation par channel (tâche 4, lot d) : deux rapporteurs distincts,
    /// un chacun sur un des deux CIDs du même émetteur → cumul de 2
    /// rapporteurs sur 2 CIDs signalés. Un CID signalé dont l'émetteur est
    /// inconnu du catalogue local reste dans l'agrégat global mais absent du
    /// résultat par channel (limite documentée).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn report_counts_by_channel_joins_reports_with_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let node = spawn_node(dir.path(), "n").await;

        let issuer_kp = Keypair::generate_ed25519();
        let issuer = issuer_kp.public().to_peer_id();
        let cid_a = cid_for(b"report-a");
        let cid_b = cid_for(b"report-b");
        node.apply_feed_for_tests(Feed::build_signed(&issuer_kp, 1, &[cid_a, cid_b]).unwrap())
            .unwrap();

        let reporter1 = Keypair::generate_ed25519();
        let reporter2 = Keypair::generate_ed25519();
        {
            let mut book = node.reports.lock().unwrap();
            book.apply(&Report::build_signed(&reporter1, &cid_a, "denylist").unwrap())
                .unwrap();
            book.apply(&Report::build_signed(&reporter2, &cid_b, "denylist").unwrap())
                .unwrap();
        }

        let by_channel = node.report_counts_by_channel();
        assert_eq!(by_channel.len(), 1);
        assert_eq!(
            by_channel[0],
            (
                issuer,
                ReportTally {
                    trusted: 0,
                    others: 2
                },
                2
            )
        );

        // CID hors catalogue : compté globalement, absent du join par channel.
        let unknown_cid = cid_for(b"report-unknown");
        node.reports
            .lock()
            .unwrap()
            .apply(&Report::build_signed(&reporter1, &unknown_cid, "denylist").unwrap())
            .unwrap();

        assert_eq!(node.report_counts_by_channel(), by_channel);
        assert!(node
            .report_counts()
            .iter()
            .any(|(cid, _)| *cid == unknown_cid));
    }

    /// Attribution sans collision : lister un CID dans son feed ne prouve pas
    /// qu'on en est le publieur (invariant anti-censure du lot d / ADR 0011).
    /// Un CID revendiqué par DEUX émetteurs n'est donc attribué à aucun des
    /// deux — sinon un publieur hostile volerait (ou blanchirait) les
    /// signalements d'un tiers en recopiant ses CIDs. Un CID revendiqué par un
    /// seul émetteur reste attribué normalement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn contested_cid_is_attributed_to_no_channel() {
        let dir = tempfile::tempdir().unwrap();
        let node = spawn_node(dir.path(), "n").await;

        let honest_kp = Keypair::generate_ed25519();
        let hostile_kp = Keypair::generate_ed25519();
        let honest = honest_kp.public().to_peer_id();
        let contested = cid_for(b"contested");
        let own = cid_for(b"own");

        // L'honnête liste les deux CIDs, l'hostile recopie le premier.
        node.apply_feed_for_tests(Feed::build_signed(&honest_kp, 1, &[contested, own]).unwrap())
            .unwrap();
        node.apply_feed_for_tests(Feed::build_signed(&hostile_kp, 1, &[contested]).unwrap())
            .unwrap();

        let reporter1 = Keypair::generate_ed25519();
        let reporter2 = Keypair::generate_ed25519();
        {
            let mut book = node.reports.lock().unwrap();
            book.apply(&Report::build_signed(&reporter1, &contested, "denylist").unwrap())
                .unwrap();
            book.apply(&Report::build_signed(&reporter2, &contested, "denylist").unwrap())
                .unwrap();
            book.apply(&Report::build_signed(&reporter1, &own, "denylist").unwrap())
                .unwrap();
        }

        let by_channel = node.report_counts_by_channel();
        assert_eq!(
            by_channel,
            vec![(
                honest,
                ReportTally {
                    trusted: 0,
                    others: 1
                },
                1
            )],
            "seul le CID non contesté est attribué, et à son unique revendiquant"
        );
    }

    /// Régression : avec la validation applicative activée (les messages ne
    /// sont plus relayés automatiquement), un feed VALIDE doit toujours être
    /// relayé de proche en proche — A n'est pas connecté à C, seul B peut
    /// transmettre, ce qu'il ne fait que s'il rapporte l'acceptation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn valid_feed_is_forwarded_across_a_relay_hop() {
        let dir = tempfile::tempdir().unwrap();
        let node_a = spawn_node(dir.path(), "fa").await;
        let node_b = spawn_node(dir.path(), "fb").await;
        let node_c = spawn_node(dir.path(), "fc").await;

        let addr_b = node_b
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        for node in [&node_a, &node_c] {
            node.add_address(node_b.peer_id(), addr_b.clone())
                .await
                .unwrap();
            node.dial(addr_b.clone()).await.unwrap();
        }

        let cid = cid_for(b"contenu relaye");
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                node_a.publish_feed(&[cid]).await.unwrap();
                if node_c.catalog_cids().contains(&cid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("un feed valide doit traverser le saut de relais gossip");
    }

    /// Un tiers ne doit pas pouvoir écraser le record DHT du feed d'un créateur
    /// avec des octets arbitraires : les nœuds stockeurs valident (signature +
    /// correspondance clé/émetteur) avant de stocker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_feed_record_survives_overwrite_by_third_party() {
        let dir = tempfile::tempdir().unwrap();
        let storer = spawn_node(dir.path(), "s").await;
        let victim = spawn_node(dir.path(), "v").await;
        let attacker = spawn_node(dir.path(), "a").await;

        let addr_s = storer
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        for node in [&victim, &attacker] {
            node.add_address(storer.peer_id(), addr_s.clone())
                .await
                .unwrap();
            node.dial(addr_s.clone()).await.unwrap();
        }

        let victim_peer = victim.peer_id();
        let published = vec![cid_for(b"contenu du feed de la victime")];

        // La victime publie son feed jusqu'à ce qu'il soit découvrable par
        // l'attaquant (le temps que la table de routage converge).
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                victim.publish_feed(&published).await.unwrap();
                if attacker.fetch_feed(victim_peer).await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le feed légitime doit être découvrable avant l'attaque");

        // Attaque : PUT d'octets arbitraires sous la clé du feed de la victime.
        // Sans filtrage des records, les nœuds stockeurs remplacent le record
        // légitime et la découverte du feed est cassée.
        let (tx, rx) = oneshot::channel();
        attacker
            .cmd_tx
            .send(Command::PutRecord {
                key: feed_record_key(&victim_peer),
                value: b"pas un feed valide".to_vec(),
                tx,
            })
            .await
            .unwrap();
        let _ = rx.await;

        // Le feed légitime doit toujours être découvrable après l'attaque.
        let feed = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(feed) = attacker.fetch_feed(victim_peer).await.unwrap() {
                    break feed;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le feed légitime doit survivre à la tentative d'écrasement");
        assert_eq!(feed.cids().unwrap(), published);
    }

    /// Nouveau contrat (retrait de seed-what-you-consume) : `get` par défaut
    /// (`StorePolicy::Stream`) rend les octets mais n'engage plus le nœud à
    /// seeder — ni cache local, ni provider record.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_default_does_not_store_or_provide() {
        let dir = tempfile::tempdir().unwrap();
        let node_a = spawn_node(dir.path(), "sa").await;
        let node_b = spawn_node(dir.path(), "sb").await;

        let addr_a = node_a
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        node_b
            .add_address(node_a.peer_id(), addr_a.clone())
            .await
            .unwrap();
        node_b.dial(addr_a).await.unwrap();

        let payload = b"contenu simplement streame".to_vec();
        let cid = node_a.add(&payload).await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(b) = node_b.get(cid).await {
                    return b;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le transfert doit aboutir");
        assert_eq!(received, payload);

        assert!(
            !node_b.blockstore().has(&cid),
            "Stream ne doit pas mettre le bloc en cache"
        );
        // Laisse le temps à une éventuelle (mauvaise) réannonce de se produire.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let providers = node_a.get_providers(cid).await.unwrap();
        assert!(
            !providers.contains(&node_b.peer_id()),
            "Stream ne doit pas faire de B un fournisseur"
        );
    }

    /// `get_with(Seed)` reproduit l'ancien comportement : cache local ET
    /// annonce (le nœud devient fournisseur découvrable).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_with_seed_stores_and_provides() {
        let dir = tempfile::tempdir().unwrap();
        let node_a = spawn_node(dir.path(), "sda").await;
        let node_b = spawn_node(dir.path(), "sdb").await;

        let addr_a = node_a
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        node_b
            .add_address(node_a.peer_id(), addr_a.clone())
            .await
            .unwrap();
        node_b.dial(addr_a).await.unwrap();

        let payload = b"contenu explicitement seede".to_vec();
        let cid = node_a.add(&payload).await.unwrap();

        let received = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Ok(b) = node_b.get_with(cid, StorePolicy::Seed).await {
                    return b;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le transfert doit aboutir");
        assert_eq!(received, payload);
        assert!(
            node_b.blockstore().has(&cid),
            "Seed doit mettre le bloc en cache"
        );

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let providers = node_a.get_providers(cid).await.unwrap();
                if providers.contains(&node_b.peer_id()) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("Seed doit faire de B un fournisseur découvrable");
    }

    /// Annonce par racine (ADR 0012) : un segment stocké par `put_block`
    /// n'est JAMAIS annoncé — seul son manifeste (root) l'est. Il reste
    /// récupérable via l'indice de racine (les fournisseurs du manifeste sont
    /// interrogés, et tout bloc détenu est servi), et un segment récupéré en
    /// `Seed` sous indice est mis en cache SANS être annoncé.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn segments_are_not_provided_but_fetchable_via_root_hint() {
        let dir = tempfile::tempdir().unwrap();
        let node_a = spawn_node(dir.path(), "roota").await;
        let node_b = spawn_node(dir.path(), "rootb").await;

        let addr_a = node_a
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        node_b
            .add_address(node_a.peer_id(), addr_a.clone())
            .await
            .unwrap();
        node_b.dial(addr_a).await.unwrap();

        let payload = b"segment jamais annonce".to_vec();
        let seg = node_a.put_block(&payload).await.unwrap();
        let manifest = HlsManifest::new(
            1.0,
            vec![HlsSegment {
                cid: seg.to_string(),
                duration: 1.0,
            }],
        );
        let m = node_a
            .add(manifest.to_json().unwrap().as_bytes())
            .await
            .unwrap();

        // Le manifeste est annoncé, pas le segment.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if node_b
                    .get_providers(m)
                    .await
                    .map(|p| p.contains(&node_a.peer_id()))
                    .unwrap_or(false)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le manifeste (root) doit être annoncé par A");
        assert!(
            node_b.get_providers(seg).await.unwrap().is_empty(),
            "un segment ne doit jamais avoir de fournisseur annoncé"
        );

        // Sans indice : introuvable. Avec indice de racine : récupéré.
        assert!(
            matches!(
                node_b.get_with_root(seg, StorePolicy::Stream, None).await,
                Err(CoreError::NoProviders(_))
            ),
            "sans indice de racine, un segment non annoncé est introuvable"
        );
        assert_eq!(
            node_b
                .get_with_root(seg, StorePolicy::Stream, Some(m))
                .await
                .unwrap(),
            payload
        );

        // Seed sous indice de racine : mis en cache, mais PAS annoncé.
        node_b
            .get_with_root(seg, StorePolicy::Seed, Some(m))
            .await
            .unwrap();
        assert!(
            node_b.blockstore().has(&seg),
            "Seed doit mettre le segment en cache"
        );
        // Laisse le temps à une éventuelle (mauvaise) annonce de se propager.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            node_b.get_providers(seg).await.unwrap().is_empty(),
            "un segment seedé sous indice de racine ne doit pas être annoncé"
        );
    }

    /// I1 (revue finale, ADR 0012) : un segment perdu par TOUS les
    /// fournisseurs du manifeste doit rendre `NoProviders` (déclencheur du
    /// repli de récupération froide, ADR 0008) — pas `BlockNotFound`. B
    /// annonce un manifeste (devient son seul fournisseur) mais ne détient
    /// jamais le segment qu'il référence ; C, armé du seul indice de racine,
    /// épuise le fournisseur du root (B répond « pas trouvé »), retombe sur
    /// les fournisseurs du CID nu (vide — personne n'a jamais annoncé le
    /// segment), et doit conclure à `NoProviders`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn segment_unheld_by_every_manifest_provider_yields_no_providers() {
        let dir = tempfile::tempdir().unwrap();
        let node_b = spawn_node(dir.path(), "i1b").await;
        let node_c = spawn_node(dir.path(), "i1c").await;

        let addr_b = node_b
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        node_c
            .add_address(node_b.peer_id(), addr_b.clone())
            .await
            .unwrap();
        node_c.dial(addr_b).await.unwrap();

        // B annonce un manifeste mais ne détient (ni n'annonce) jamais le
        // segment qu'il référence : aucun fournisseur du segment n'existera.
        let m = node_b.add(b"manifeste sans son segment").await.unwrap();
        let seg = cid_for(b"segment jamais detenu par personne");
        assert!(
            !node_b.blockstore().has(&seg),
            "précondition : B ne détient jamais ce segment"
        );

        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if node_c
                    .get_providers(m)
                    .await
                    .map(|p| p.contains(&node_b.peer_id()))
                    .unwrap_or(false)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
        .expect("le manifeste (root) doit être annoncé par B");

        assert!(
            matches!(
                node_c
                    .get_with_root(seg, StorePolicy::Stream, Some(m))
                    .await,
                Err(CoreError::NoProviders(_))
            ),
            "un segment introuvable chez tous les fournisseurs du root doit \
             rendre NoProviders (repli froid), pas BlockNotFound"
        );
    }

    /// Le checkpoint modération #2 s'applique dans les deux politiques : un
    /// CID matché est refusé sans jamais être stocké, que la politique
    /// demandée soit `Stream` ou `Seed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn moderation_checkpoint_applies_in_both_policies() {
        let dir = tempfile::tempdir().unwrap();
        let forbidden = b"contenu interdit, seed ou stream".to_vec();
        let bad_cid = cid_for(&forbidden);

        let kp_a = Keypair::generate_ed25519();
        let bs_a = Blockstore::open(dir.path().join("ma")).unwrap();
        let node_a = Node::new(kp_a, bs_a).await.unwrap();
        let addr_a = node_a
            .listen("/ip4/127.0.0.1/tcp/0".parse().unwrap())
            .await
            .unwrap();
        node_a.add(&forbidden).await.unwrap();

        let issuer = identity::load_or_generate(dir.path().join("issuer.key")).unwrap();
        let dl =
            Denylist::build_signed("test", "2026-06-24T00:00:00Z", &issuer, 1, &[bad_cid], &[])
                .unwrap();
        let mut moderation = Moderation::empty();
        moderation.subscribe(&dl).unwrap();

        for (name, policy) in [
            ("mb-stream", StorePolicy::Stream),
            ("mb-seed", StorePolicy::Seed),
        ] {
            let kp_b = Keypair::generate_ed25519();
            let bs_b = Blockstore::open(dir.path().join(name)).unwrap();
            let node_b = Node::with_moderation(kp_b, bs_b, moderation.clone())
                .await
                .unwrap();
            node_b
                .add_address(node_a.peer_id(), addr_a.clone())
                .await
                .unwrap();
            node_b.dial(addr_a.clone()).await.unwrap();

            let err = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    match node_b.get_with(bad_cid, policy).await {
                        Err(CoreError::Moderated(_)) => return true,
                        Err(CoreError::NoProviders(_)) | Err(CoreError::BlockNotFound(_)) => {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        }
                        other => panic!("résultat inattendu: {other:?}"),
                    }
                }
            })
            .await
            .expect("le refus doit survenir");
            assert!(err, "le checkpoint #2 doit refuser {policy:?}");
            assert!(
                !node_b.blockstore().has(&bad_cid),
                "aucun stockage sous {policy:?}"
            );
        }
    }

    /// Le débrayage de repli froid (tâche CS-b 1, décision A) est lisible/
    /// modifiable et **persisté** même dans un build par défaut (sans la
    /// feature `cold-storage`) — seul l'effet réseau du repli reste gaté, pas
    /// le réglage lui-même.
    #[tokio::test]
    async fn cold_retrieval_toggle_persists_without_feature() {
        let dir = tempfile::tempdir().unwrap();
        {
            let node = Node::open_isolated(dir.path()).await.unwrap();
            assert!(node.cold_retrieval_enabled(), "défaut = actif");
            node.set_cold_retrieval(false).unwrap();
            assert!(!node.cold_retrieval_enabled());
        }
        // Réouverture : le dotfile .cold_enabled doit relire false.
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(!node.cold_retrieval_enabled(), "persisté à la réouverture");
    }

    /// Ouverture d'une session de lecture progressive : la playlist servie par
    /// le serveur local pointe sur des noms d'index, un segment déjà présent
    /// localement est servi tel quel, et `close_stream` purge le répertoire de
    /// session (puis reste idempotent).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_stream_serves_playlist_and_close_purges_dir() {
        let dir = tempfile::tempdir().unwrap();
        let kp = Keypair::generate_ed25519();
        let bs = Blockstore::open(dir.path().join("blocks")).unwrap();
        let node = Node::with_moderation(kp, bs, Moderation::empty())
            .await
            .unwrap();
        let seg = node.add(b"segment local").await.unwrap();
        let manifest = HlsManifest::new(
            1.0,
            vec![crate::ingest::HlsSegment {
                cid: seg.to_string(),
                duration: 1.0,
            }],
        );
        let mcid = node
            .add(manifest.to_json().unwrap().as_bytes())
            .await
            .unwrap();

        let info = node.open_stream(mcid).await.unwrap();
        assert_eq!(info.total_segments, 1);
        let playlist = reqwest::get(&info.url).await.unwrap().text().await.unwrap();
        assert!(playlist.contains("0.ts"), "playlist inattendue: {playlist}");
        let seg_url = info.url.replace("index.m3u8", "0.ts");
        assert_eq!(
            reqwest::get(&seg_url)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"segment local"
        );
        let st = node.stream_status(info.id).unwrap();
        assert_eq!(st.total_segments, 1);

        let session_dir = crate::stream::streams_root(node.blockstore()).join(info.id.to_string());
        assert!(session_dir.exists());
        node.close_stream(info.id).await;
        assert!(!session_dir.exists());
        assert!(node.stream_status(info.id).is_err());
        node.close_stream(info.id).await; // idempotent
    }

    /// Le débrayage mDNS (tâche 2) est lisible/modifiable et **persisté**
    /// (dotfile `.mdns_enabled`, défaut actif) — même patron que
    /// `cold_retrieval_toggle_persists_without_feature`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mdns_setting_persists_and_defaults_to_true() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open(dir.path()).await.unwrap();
        assert!(node.mdns_enabled());
        node.set_mdns(false).unwrap();
        drop(node);
        let node = Node::open(dir.path()).await.unwrap();
        assert!(!node.mdns_enabled());
    }

    /// Deux feeds listent le MÊME manifeste, un seul émetteur est souscrit :
    /// `catalog_entry_for_manifest` doit élire le souscrit, quel que soit
    /// l'ordre d'itération (non déterministe) de la `HashMap` du catalogue.
    /// Sans cette préférence, un tiers qui liste le manifeste d'un créateur
    /// suivi ferait retomber sa lecture en `Stream` au hasard.
    ///
    /// **Déterminisme** : un SEUL nœud, donc une seule `HashMap` de catalogue,
    /// donc un seul ordre d'itération — inconnu, mais fixe pour la durée du
    /// test. L'abonnement bascule d'un émetteur à l'autre sur ce catalogue
    /// inchangé : quel que soit cet ordre, l'une des deux assertions porte
    /// forcément sur un émetteur qui n'est PAS en tête, celle que l'ancien
    /// « prendre la première entrée venue » échouerait. Le test détecte donc
    /// la régression à coup sûr, pas trois fois sur quatre.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_entry_for_manifest_prefers_a_subscribed_issuer() {
        let dir = tempfile::tempdir().unwrap();
        let kp_x = Keypair::generate_ed25519();
        let kp_y = Keypair::generate_ed25519();
        let x = identity::peer_id(&kp_x);
        let y = identity::peer_id(&kp_y);

        // Un manifeste quelconque, revendiqué par les deux feeds.
        let manifest_cid = crate::content::cid_for(b"manifeste revendique par deux emetteurs");

        let bs = Blockstore::open(dir.path().join("cat")).unwrap();
        let node = Node::with_moderation(Keypair::generate_ed25519(), bs, Moderation::empty())
            .await
            .unwrap();
        for kp in [&kp_x, &kp_y] {
            let feed = Feed::build_signed(kp, 1, &[manifest_cid]).unwrap();
            node.apply_feed_for_tests(feed).unwrap();
        }
        assert_eq!(
            node.catalog_entries().len(),
            2,
            "les deux feeds doivent être au catalogue"
        );

        node.subscribe(x).unwrap();
        assert_eq!(
            node.catalog_entry_for_manifest(&manifest_cid)
                .expect("une entrée revendique ce manifeste")
                .issuer,
            x,
            "l'émetteur SOUSCRIT doit être élu, jamais celui qui liste le CID sans être suivi"
        );

        // Même catalogue, même ordre : seul l'abonnement change de camp.
        node.unsubscribe(x).unwrap();
        node.subscribe(y).unwrap();
        assert_eq!(
            node.catalog_entry_for_manifest(&manifest_cid)
                .expect("une entrée revendique ce manifeste")
                .issuer,
            y,
            "l'élection doit suivre l'abonnement, pas l'ordre d'itération du catalogue"
        );
    }

    /// Le réglage « seed de ce que je regarde » (spec persistance §3) est
    /// lisible/modifiable et **persisté** (dotfile `.seed_watched`), **défaut
    /// inactif** — retenir hors abonnement consomme le quota, ça se demande.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seed_watched_setting_persists_and_defaults_to_false() {
        let dir = tempfile::tempdir().unwrap();
        // `open_isolated` : ce test n'a aucun besoin de mDNS, et un socket
        // multicast le couplerait aux autres nœuds de la suite.
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(!node.seed_watched());
        node.set_seed_watched(true).unwrap();
        assert!(node.seed_watched(), "effet immédiat, pas au redémarrage");
        drop(node);
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(node.seed_watched());
    }

    /// Deux nœuds sur la même machine, AUCUN dial : mDNS les met en relation.
    /// Peut être bloqué par un runner CI sans multicast → échéance généreuse
    /// et message explicite (voir ledger si passage en #[ignore]).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "mDNS multicast indisponible sur certains runners — validé par le test manuel deux machines"]
    async fn mdns_discovers_local_peer_without_dial() {
        let dir = tempfile::tempdir().unwrap();
        let a = Node::open(&dir.path().join("a")).await.unwrap();
        let b = Node::open(&dir.path().join("b")).await.unwrap();
        a.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap())
            .await
            .unwrap();
        b.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                if a.connected_peers().await.unwrap() >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
        .await
        .expect("mDNS doit découvrir le pair local (multicast bloqué sur ce runner ?)");
    }

    /// mDNS désactivé : `Toggle::from(None)` ne doit ouvrir aucun socket
    /// multicast — vérifié indirectement en s'assurant que `build_swarm`
    /// avec `mdns_enabled = false` construit sans erreur et que le
    /// comportement `mdns` est bien désactivé (`Toggle::is_enabled`).
    #[test]
    fn mdns_disabled_toggle_is_off() {
        let key = Keypair::generate_ed25519();
        let swarm = build_swarm(key, false).expect("build_swarm");
        assert!(!swarm.behaviour().mdns.is_enabled());
    }

    /// Une multiadresse `/dns4/...` doit être acceptée par `dial` sans erreur
    /// synchrone — la feature `dns` doit être branchée dans le transport
    /// (`.with_dns()`), sinon `Swarm::dial` échouerait immédiatement faute de
    /// transport capable de résoudre `/dns4/`.
    #[tokio::test]
    async fn dns_multiaddr_dials_without_sync_error() {
        let key = Keypair::generate_ed25519();
        let peer = PeerId::random();
        let mut swarm = build_swarm(key, false).expect("build_swarm");
        let addr: Multiaddr = format!("/dns4/localhost/tcp/1/p2p/{peer}").parse().unwrap();
        swarm
            .dial(addr)
            .expect("dial /dns4/ ne doit pas échouer synchroniquement");
    }
}
