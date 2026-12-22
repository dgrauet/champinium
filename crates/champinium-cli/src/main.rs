//! champinium-cli — outil de debug du noyau (Phase 1).
//!
//! Démo P2P entre deux nœuds :
//!   # nœud A : publie un fichier et reste en ligne pour le servir
//!   champinium-cli --data-dir /tmp/a add ./media.bin --listen /ip4/0.0.0.0/tcp/4001
//!   # -> affiche le CID et une adresse /ip4/.../tcp/4001/p2p/<peerA>
//!
//!   # nœud B : récupère le bloc via la DHT depuis A
//!   champinium-cli --data-dir /tmp/b get <CID> --peer /ip4/127.0.0.1/tcp/4001/p2p/<peerA> --out ./out.bin

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use champinium_core::feed::FeedEntry;
use champinium_core::identity::{load_or_generate, peer_id};
use champinium_core::p2p::split_peer_id;
use champinium_core::{channel_link, Cid, CoreError, Denylist, Node, PeerId};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "champinium-cli", about = "Debug CLI du noyau Champinium")]
struct Cli {
    /// Répertoire de données du nœud (clé d'identité + blocs).
    #[arg(long, default_value = ".champinium")]
    data_dir: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Affiche le PeerId du nœud.
    Id,
    /// Démarre un nœud qui écoute (et se connecte à des bootstrap), puis reste
    /// en ligne. Le feed rediffusé réutilise les métadonnées déjà déclarées
    /// (titre/tags/provenance) pour chaque CID connu ; seuls les CIDs jamais
    /// déclarés apparaissent en « non déclaré ».
    /// If the last feed of this node cannot be found, the blocks are served but no feed is
    /// published.
    Serve {
        #[arg(long, default_value = "/ip4/0.0.0.0/tcp/0")]
        listen: String,
        /// Adresses de bootstrap (`/ip4/.../tcp/.../p2p/<peerid>`), répétable.
        #[arg(long)]
        bootstrap: Vec<String>,
    },
    /// Publie un fichier (stocke + annonce dans la DHT), puis reste en ligne
    /// pour le servir. Le feed rediffusé réutilise les métadonnées déjà
    /// déclarées (titre/tags/provenance) pour chaque CID connu ; seuls les
    /// CIDs jamais déclarés apparaissent en « non déclaré ».
    /// If the last feed of this node cannot be found, nothing is added nor signed.
    Add {
        path: PathBuf,
        #[arg(long, default_value = "/ip4/0.0.0.0/tcp/0")]
        listen: String,
        /// Publish even if the last feed of this node cannot be found: everything it declared
        /// earlier becomes "undeclared".
        #[arg(long)]
        allow_unknown_feed: bool,
    },
    /// Récupère un bloc par CID depuis un pair.
    Get {
        cid: String,
        /// Adresse du pair `/ip4/.../tcp/.../p2p/<peerid>`.
        #[arg(long)]
        peer: String,
        /// Fichier de sortie (sinon: nombre d'octets sur stdout).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Manifeste dont ce CID est un segment (les segments ne sont pas
        /// annoncés, seule leur racine l'est).
        #[arg(long)]
        root: Option<String>,
    },
    /// Liste les fournisseurs d'un CID via la DHT.
    FindProviders {
        cid: String,
        #[arg(long)]
        peer: String,
    },
    /// Facteur de réplication mesuré d'un CID (nombre de fournisseurs DHT).
    Replication {
        cid: String,
        #[arg(long)]
        peer: String,
    },
    /// Reconstruit et affiche le catalogue en écoutant les feeds d'un pair.
    Catalog {
        /// Pair auquel se connecter `/ip4/.../tcp/.../p2p/<peerid>`.
        #[arg(long)]
        peer: String,
        /// Durée d'écoute des feeds (secondes).
        #[arg(long, default_value = "6")]
        wait: u64,
        /// Affiche uniquement les créateurs souscrits (sinon: catalogue complet).
        #[arg(long)]
        subscribed: bool,
    },
    /// Récupère le feed d'un créateur depuis la DHT (hors gossip).
    FetchFeed {
        /// Pair auquel se connecter `/ip4/.../tcp/.../p2p/<peerid>`.
        #[arg(long)]
        peer: String,
        /// PeerId du créateur dont on veut le feed.
        #[arg(long)]
        issuer: String,
    },
    /// Ingère un média (ffmpeg → HLS), publie son manifeste et reste en ligne.
    Ingest {
        path: PathBuf,
        #[arg(long, default_value = "/ip4/0.0.0.0/tcp/0")]
        listen: String,
        /// Titre du contenu (métadonnée signée, cherchable par les pairs).
        #[arg(long, default_value = "")]
        title: String,
        /// Tag du contenu (répétable ; normalisé en minuscules, cherchable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Déclaration de provenance (obligatoire, signée avec le feed) :
        /// generated | assisted | captured | undeclared.
        #[arg(long, value_parser = parse_provenance_mode)]
        provenance: champinium_core::feed::ProvenanceMode,
        /// Outil ou modèle utilisé (répétable, ≤ 8 ; normalisé, cherchable).
        #[arg(long = "tool")]
        tools: Vec<String>,
        /// Publish even if the last feed of this node cannot be found: its earlier declarations
        /// are lost.
        #[arg(long)]
        allow_unknown_feed: bool,
    },
    /// Recherche locale (titres/tags du catalogue reconstruit en écoutant).
    Search {
        query: String,
        /// Pair auquel se connecter `/ip4/.../tcp/.../p2p/<peerid>`.
        #[arg(long)]
        peer: String,
        /// Durée d'écoute des feeds avant la recherche (secondes).
        #[arg(long, default_value = "6")]
        wait: u64,
    },
    /// Recherche par tag via la DHT (découverte hors gossip).
    SearchTag {
        tag: String,
        #[arg(long)]
        peer: String,
    },
    /// Export hors ligne : télécharge TOUT un HLS (manifeste + segments) dans un répertoire. Pour lire, préférer `stream`.
    FetchHls {
        /// CID du manifeste HLS.
        manifest: String,
        #[arg(long)]
        peer: String,
        /// Répertoire de sortie (recevra index.m3u8 + segments).
        #[arg(long)]
        out: PathBuf,
    },
    /// Lecture progressive : ouvre une session HLS locale et affiche son URL
    /// (à donner à ffplay/VLC) ; reste en vie jusqu'à Ctrl-C.
    Stream {
        /// CID du manifeste HLS.
        manifest: String,
        #[arg(long)]
        peer: String,
    },
    /// S'abonne à un créateur (par lien ou PeerId nu).
    Subscribe {
        /// Lien `champinium://channel/<peerid>` ou PeerId nu.
        link_or_peerid: String,
        /// Adresse du pair `/ip4/.../tcp/.../p2p/<peerid>` (optionnel, pour le fetch immédiat).
        #[arg(long)]
        peer: Option<String>,
    },
    /// Se désabonne d'un créateur.
    Unsubscribe {
        /// PeerId du créateur.
        peerid: String,
    },
    /// Liste les créateurs souscrits avec leurs liens.
    Subscriptions,
    /// Bloque un créateur localement (par lien ou PeerId nu) — préférence
    /// privée, jamais publiée.
    Block {
        /// Lien `champinium://channel/<peerid>` ou PeerId nu.
        link_or_peerid: String,
    },
    /// Débloque un créateur bloqué localement.
    Unblock {
        /// PeerId du créateur.
        peerid: String,
    },
    /// Liste les créateurs bloqués localement avec leurs liens.
    Blocked,
    /// Affiche (et éventuellement définit) le quota de seed proactif.
    Quota {
        /// Nouveau quota en octets (sinon: affiche seulement l'état courant).
        #[arg(long)]
        set: Option<u64>,
    },
    /// Épingle un manifeste (exempté d'éviction par le seed proactif).
    Pin {
        /// CID du manifeste.
        manifest_cid: String,
    },
    /// Retire l'épinglage d'un manifeste (redevient évictable sous quota).
    Unpin {
        /// CID du manifeste.
        manifest_cid: String,
    },
    /// Affiche les signalements agrégés localement (matière première pour un
    /// éditeur de denylist — aucun effet automatique).
    Reports {
        /// Regroupe par émetteur (jointure locale rapports × catalogue)
        /// au lieu des compteurs globaux par CID.
        #[arg(long)]
        by_channel: bool,
        /// Inclut les signalements qu'aucune clé de confiance (éditeur de
        /// denylist souscrit) n'a émis. Par défaut ils sont masqués : une
        /// identité Ed25519 est gratuite, un compteur « autres » seul ne dit
        /// rien. C'est aussi le seul moyen de voir les signalements émis par
        /// ce nœud lui-même : sa propre clé n'est pas un éditeur de denylist
        /// souscrit, ses refus tombent donc à l'étage « autres ».
        #[arg(long)]
        all: bool,
    },
    /// Affiche (et éventuellement définit) le débrayage du repli de
    /// récupération froid.
    #[cfg(feature = "cold-storage")]
    ColdRetrieval {
        /// `on` ou `off`.
        #[arg(long)]
        set: Option<String>,
    },
    /// Listes de modération : suivi d'éditeurs, outillage éditeur.
    Denylist {
        #[command(subcommand)]
        action: DenylistCmd,
    },
    /// Affiche les bootstraps connus (compilés ∪ persistés) ; `--add` en
    /// ajoute un nouveau, persisté (ADR 0013).
    Bootstraps {
        /// Adresse `/ip4/.../tcp/.../p2p/<peerid>` à ajouter.
        #[arg(long)]
        add: Option<String>,
    },
    /// Affiche (et éventuellement définit) le seed de ce que l'utilisateur
    /// regarde, hors abonnement (sous le même quota que les abonnements,
    /// évincé avant eux, jamais épinglé ; effet immédiat).
    SeedWatched {
        /// `on` ou `off`.
        #[arg(long)]
        set: Option<String>,
    },
}

#[derive(Subcommand)]
enum DenylistCmd {
    /// État des éditeurs suivis (l'éditeur projet est toujours présent).
    Sources,
    /// Suit un éditeur (lien champinium://denylist/<peerid> ou PeerId nu).
    Follow {
        link_or_peerid: String,
        #[arg(long)]
        peer: Option<String>,
    },
    /// Cesse de suivre un éditeur tiers (l'éditeur projet ne peut pas l'être).
    Unfollow { peerid: String },
    /// Signe une liste HORS nœud avec une clé d'éditeur (générée si absente).
    Sign {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        seq: u64,
        #[arg(long = "cid")]
        cids: Vec<String>,
        #[arg(long = "key-entry")]
        key_entries: Vec<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Publie une liste signée dans la DHT depuis ce nœud.
    Publish {
        file: PathBuf,
        #[arg(long)]
        peer: String,
    },
    /// Vérifie et affiche une liste signée.
    Show { file: PathBuf },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "champinium_core=info,champinium_cli=info".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Id => {
            let kp = load_or_generate(cli.data_dir.join("node.key"))?;
            println!("{}", peer_id(&kp));
        }
        Cmd::Serve { listen, bootstrap } => {
            let node = build_node(&cli.data_dir).await?;
            let addr = node
                .listen(listen.parse().context("multiaddr d'écoute invalide")?)
                .await?;
            connect_bootstraps(&node, &bootstrap).await?;
            let dialed = node.bootstrap().await?;
            println!("bootstrap : {dialed} dial(s) lancé(s)");
            // Announces a feed of the content already held, broadcast again periodically. Without
            // this node's last feed there is no way to tell what was declared: serve the blocks,
            // but leave the published feed alone.
            let all = node.blockstore().list()?;
            if !all.is_empty() {
                match known_own_entries(&node, OWN_FEED_WAIT, false).await {
                    Ok(known) => {
                        let entries = entries_for(&known, &all);
                        node.publish_feed_with(&entries).await?;
                        spawn_feed_republisher_with(node.clone(), entries);
                    }
                    Err(e) => eprintln!("feed not published, blocks still served: {e:#}"),
                }
            }
            print_identity(&node, &addr);
            println!("nœud en ligne — Ctrl-C pour arrêter.");
            tokio::signal::ctrl_c().await?;
        }
        Cmd::Add {
            path,
            listen,
            allow_unknown_feed,
        } => {
            let node = build_node(&cli.data_dir).await?;
            let addr = node
                .listen(listen.parse().context("multiaddr d'écoute invalide")?)
                .await?;
            // Before storing anything: a refusal must leave the node as it was.
            let known = known_own_entries(&node, OWN_FEED_WAIT, allow_unknown_feed).await?;
            let bytes = tokio::fs::read(&path)
                .await
                .with_context(|| format!("lecture de {}", path.display()))?;
            let cid = node.add(&bytes).await?;
            println!("CID: {cid}");
            // Annonce un feed signé listant tout le contenu local, rediffusé
            // périodiquement pour les pairs qui se connectent plus tard, en
            // réutilisant les métadonnées déjà déclarées pour chaque CID connu
            // (jamais d'écrasement d'une déclaration existante).
            let all = node.blockstore().list()?;
            let entries = entries_for(&known, &all);
            node.publish_feed_with(&entries).await?;
            spawn_feed_republisher_with(node.clone(), entries);
            print_identity(&node, &addr);
            println!("contenu publié + feed annoncé — ce nœud le sert. Ctrl-C pour arrêter.");
            tokio::signal::ctrl_c().await?;
        }
        Cmd::Get {
            cid,
            peer,
            out,
            root,
        } => {
            let cid: Cid = cid.parse().context("CID invalide")?;
            let root = root
                .map(|r| r.parse::<Cid>())
                .transpose()
                .context("CID de racine invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let bytes = fetch_with_retry(&node, cid, root).await?;
            match out {
                Some(p) => {
                    tokio::fs::write(&p, &bytes).await?;
                    println!("{} octets écrits dans {}", bytes.len(), p.display());
                }
                None => println!("{} octets reçus (CID vérifié)", bytes.len()),
            }
        }
        Cmd::FindProviders { cid, peer } => {
            let cid: Cid = cid.parse().context("CID invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let providers = node.get_providers(cid).await?;
            if providers.is_empty() {
                println!("aucun fournisseur trouvé");
            } else {
                for p in providers {
                    println!("{p}");
                }
            }
        }
        Cmd::Replication { cid, peer } => {
            let cid: Cid = cid.parse().context("CID invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let n = node.replication_factor(cid).await?;
            println!("facteur de réplication: {n} fournisseur(s)");
        }
        Cmd::Catalog {
            peer,
            wait,
            subscribed,
        } => {
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            // Écoute les feeds diffusés en gossipsub pendant `wait` secondes.
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            let entries = if subscribed {
                node.catalog_subscribed()
            } else {
                node.catalog_entries()
            };
            if entries.is_empty() {
                let msg = if subscribed {
                    "aucun créateur souscrit avec contenu"
                } else {
                    "catalogue vide (aucun feed reçu)"
                };
                println!("{msg}");
            } else {
                for e in entries {
                    println!("créateur {} (seq {}) :", e.issuer, e.seq);
                    for item in &e.items {
                        let title = if item.title.is_empty() {
                            "(sans titre)"
                        } else {
                            &item.title
                        };
                        println!(
                            "  {} {title} — {}",
                            provenance_label(&item.provenance),
                            item.cid
                        );
                    }
                }
            }
        }
        Cmd::FetchFeed { peer, issuer } => {
            let issuer: champinium_core::PeerId =
                issuer.parse().context("PeerId d'émetteur invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            match fetch_feed_with_retry(&node, issuer).await? {
                Some(feed) => {
                    println!("feed de {issuer} (seq {}) :", feed.seq);
                    for c in feed.cids()? {
                        println!("  {c}");
                    }
                }
                None => println!("aucun feed trouvé dans la DHT pour {issuer}"),
            }
        }
        Cmd::Ingest {
            path,
            listen,
            title,
            tags,
            provenance,
            tools,
            allow_unknown_feed,
        } => {
            if tools.len() > champinium_core::feed::MAX_TOOLS_PER_ENTRY {
                anyhow::bail!(
                    "au plus {} outils",
                    champinium_core::feed::MAX_TOOLS_PER_ENTRY
                );
            }
            let node = build_node(&cli.data_dir).await?;
            let addr = node
                .listen(listen.parse().context("multiaddr d'écoute invalide")?)
                .await?;
            // The feed is replaced as a whole: keep what this node already declared, otherwise the
            // next `add` would find these contents undeclared.
            let known = known_own_entries(&node, OWN_FEED_WAIT, allow_unknown_feed).await?;
            let manifest_cid = node.ingest_file(&path).await?;
            println!("Manifeste HLS: {manifest_cid}");
            let entry = FeedEntry {
                cid: manifest_cid.to_string(),
                title,
                tags,
                provenance: champinium_core::feed::Provenance {
                    mode: provenance,
                    tools,
                },
            };
            let entries = with_entry(known, entry);
            node.publish_feed_with(&entries).await?;
            spawn_feed_republisher_with(node.clone(), entries);
            print_identity(&node, &addr);
            println!("média ingéré + feed annoncé — ce nœud le sert. Ctrl-C pour arrêter.");
            tokio::signal::ctrl_c().await?;
        }
        Cmd::Search { query, peer, wait } => {
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            // Laisse le catalogue se reconstruire par écoute gossip.
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            print_hits(&node.search(&query));
        }
        Cmd::SearchTag { tag, peer } => {
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let hits = search_tag_with_retry(&node, &tag).await?;
            print_hits(&hits);
        }
        Cmd::FetchHls {
            manifest,
            peer,
            out,
        } => {
            let manifest_cid: Cid = manifest.parse().context("CID de manifeste invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let playlist = fetch_hls_with_retry(&node, manifest_cid, &out).await?;
            println!("HLS reconstruit: {}", playlist.display());
        }
        Cmd::Stream { manifest, peer } => {
            let manifest_cid: Cid = manifest.parse().context("CID de manifeste invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            connect_peer(&node, &peer).await?;
            let info = open_stream_with_retry(&node, manifest_cid).await?;
            println!("{}", info.url);
            eprintln!(
                "session {} — {} segment(s) — Ctrl-C pour fermer",
                info.id, info.total_segments
            );
            let mut events = node.subscribe_stream();
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    r = events.recv() => {
                        match r {
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                if let Ok(st) = node.stream_status(info.id) {
                                    match st.failed_reason {
                                        Some(reason) => eprintln!("échec: {reason}"),
                                        None => eprintln!("{}/{}", st.fetched_segments, st.total_segments),
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
            node.close_stream(info.id).await;
            eprintln!("session fermée");
        }
        Cmd::Subscribe {
            link_or_peerid,
            peer,
        } => {
            let issuer: PeerId =
                channel_link::parse(&link_or_peerid).context("lien ou PeerId invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
            if let Some(peer_addr) = peer {
                connect_peer(&node, &peer_addr).await?;
            }
            node.subscribe(issuer)?;
            println!("abonné à {}", channel_link::format(&issuer));
        }
        Cmd::Unsubscribe { peerid } => {
            let issuer: PeerId = peerid.parse().context("PeerId invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.unsubscribe(issuer)?;
            println!("désabonné de {}", channel_link::format(&issuer));
        }
        Cmd::Subscriptions => {
            let node = build_node(&cli.data_dir).await?;
            let subs = node.subscriptions();
            if subs.is_empty() {
                println!("aucun abonnement");
            } else {
                for issuer in subs {
                    println!("{}", channel_link::format(&issuer));
                }
            }
        }
        Cmd::Block { link_or_peerid } => {
            let issuer: PeerId =
                channel_link::parse(&link_or_peerid).context("lien ou PeerId invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.block_channel(issuer).await?;
            println!("bloqué: {}", channel_link::format(&issuer));
        }
        Cmd::Unblock { peerid } => {
            let issuer: PeerId = peerid.parse().context("PeerId invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.unblock_channel(issuer)?;
            println!("débloqué: {}", channel_link::format(&issuer));
        }
        Cmd::Blocked => {
            let node = build_node(&cli.data_dir).await?;
            let blocked = node.blocked_channels();
            if blocked.is_empty() {
                println!("aucun channel bloqué");
            } else {
                for issuer in blocked {
                    println!("{}", channel_link::format(&issuer));
                }
            }
        }
        Cmd::Quota { set } => {
            let node = build_node(&cli.data_dir).await?;
            if let Some(bytes) = set {
                node.set_seed_quota(bytes)?;
            }
            let (used, quota) = node.storage_stats();
            println!("utilisé: {used} octet(s) / quota: {quota} octet(s)");
        }
        Cmd::Pin { manifest_cid } => {
            let manifest_cid: Cid = manifest_cid.parse().context("CID de manifeste invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.pin(manifest_cid)?;
            println!("épinglé: {manifest_cid}");
        }
        Cmd::Unpin { manifest_cid } => {
            let manifest_cid: Cid = manifest_cid.parse().context("CID de manifeste invalide")?;
            let node = build_node(&cli.data_dir).await?;
            node.unpin(manifest_cid)?;
            println!("épinglage retiré: {manifest_cid}");
        }
        Cmd::Reports { by_channel, all } => {
            let node = build_node(&cli.data_dir).await?;
            // Filtre d'abord (par défaut : au moins une clé de confiance a
            // signalé), tri ensuite : la confiance d'abord, les autres en
            // second critère, puis l'identifiant pour un ordre stable d'un
            // appel à l'autre (les agrégats sortent de `HashMap`).
            if by_channel {
                let mut rows = node.report_counts_by_channel();
                rows.retain(|(_, tally, _)| all || tally.trusted >= 1);
                rows.sort_by(|a, b| {
                    b.1.trusted
                        .cmp(&a.1.trusted)
                        .then(b.1.others.cmp(&a.1.others))
                        .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
                });
                if rows.is_empty() {
                    println!(
                        "{}",
                        empty_reports_message(
                            all,
                            "aucun signalement attribuable à un émetteur connu"
                        )
                    );
                } else {
                    for (issuer, tally, cids) in rows {
                        println!(
                            "{issuer}: {} de confiance / {} autre(s) sur {cids} CID(s)",
                            tally.trusted, tally.others
                        );
                    }
                }
            } else {
                let mut rows = node.report_counts();
                rows.retain(|(_, tally)| all || tally.trusted >= 1);
                rows.sort_by(|a, b| {
                    b.1.trusted
                        .cmp(&a.1.trusted)
                        .then(b.1.others.cmp(&a.1.others))
                        .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
                });
                if rows.is_empty() {
                    println!("{}", empty_reports_message(all, "aucun signalement"));
                } else {
                    for (cid, tally) in rows {
                        println!(
                            "{cid}: {} de confiance / {} autre(s)",
                            tally.trusted, tally.others
                        );
                    }
                }
            }
        }
        #[cfg(feature = "cold-storage")]
        Cmd::ColdRetrieval { set } => {
            let node = build_node(&cli.data_dir).await?;
            if let Some(value) = set {
                let enabled = match value.to_lowercase().as_str() {
                    "on" => true,
                    "off" => false,
                    other => anyhow::bail!("valeur invalide pour --set: {other} (attendu on|off)"),
                };
                node.set_cold_retrieval(enabled)?;
            }
            let state = if node.cold_retrieval_enabled() {
                "activé"
            } else {
                "désactivé"
            };
            println!("repli de récupération froid: {state}");
        }
        Cmd::Denylist { action } => match action {
            DenylistCmd::Sources => {
                let node = build_node(&cli.data_dir).await?;
                let project = node.project_issuer();
                for issuer in node.denylist_issuers() {
                    let lock = if Some(issuer) == project {
                        " [projet, verrouillée]"
                    } else {
                        ""
                    };
                    match node.denylist_source(&issuer) {
                        Some(s) => println!(
                            "{issuer}{lock} — {} — seq {} — {} CID(s), {} clé(s) — {}",
                            s.name, s.seq, s.entry_count, s.key_count, s.updated
                        ),
                        None => println!("{issuer}{lock} — jamais récupérée"),
                    }
                }
            }
            DenylistCmd::Follow {
                link_or_peerid,
                peer,
            } => {
                let issuer = channel_link::parse_denylist(&link_or_peerid)
                    .context("lien ou PeerId invalide")?;
                let node = build_node(&cli.data_dir).await?;
                node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
                if let Some(p) = peer {
                    connect_peer(&node, &p).await?;
                }
                node.subscribe_denylist_issuer(issuer)?;
                match node.fetch_denylist(issuer).await? {
                    Some(l) => println!("suivi: {issuer} — liste « {} » seq {}", l.name, l.seq),
                    None => println!(
                        "suivi: {issuer} — aucune liste trouvée pour l'instant (réessai périodique)"
                    ),
                }
            }
            DenylistCmd::Unfollow { peerid } => {
                let issuer: PeerId = peerid.parse().context("PeerId invalide")?;
                let node = build_node(&cli.data_dir).await?;
                node.unsubscribe_denylist_issuer(issuer).await?;
                println!("ne suit plus: {issuer}");
            }
            DenylistCmd::Sign {
                key,
                name,
                seq,
                cids,
                key_entries,
                out,
            } => {
                let created = !key.exists();
                let kp = load_or_generate(&key)?;
                if created {
                    eprintln!(
                        "nouvelle clé d'éditeur écrite dans {} — PeerId à diffuser : {}",
                        key.display(),
                        kp.public().to_peer_id()
                    );
                }
                let cids: Vec<Cid> = cids
                    .iter()
                    .map(|c| c.parse().context("CID invalide"))
                    .collect::<Result<_>>()?;
                let keys: Vec<PeerId> = key_entries
                    .iter()
                    .map(|k| k.parse().context("PeerId invalide"))
                    .collect::<Result<_>>()?;
                let updated = rfc3339_now();
                let dl = Denylist::build_signed(&name, &updated, &kp, seq, &cids, &keys)?;
                std::fs::write(&out, serde_json::to_string_pretty(&dl)?)?;
                println!(
                    "liste signée: {} (éditeur {}, seq {seq}, {} CID(s), {} clé(s))",
                    out.display(),
                    kp.public().to_peer_id(),
                    cids.len(),
                    keys.len()
                );
            }
            DenylistCmd::Publish { file, peer } => {
                let dl = Denylist::from_json(&std::fs::read_to_string(&file)?)?;
                dl.verify().context("liste refusée (signature ?)")?;
                let node = build_node(&cli.data_dir).await?;
                node.listen("/ip4/0.0.0.0/tcp/0".parse().unwrap()).await?;
                connect_peer(&node, &peer).await?;
                node.publish_denylist(&dl).await?;
                println!(
                    "publiée: éditeur {} seq {} — laisser tourner quelques secondes pour la propagation DHT",
                    dl.issuer_peer_id()?,
                    dl.seq
                );
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            DenylistCmd::Show { file } => {
                let dl = Denylist::from_json(&std::fs::read_to_string(&file)?)?;
                dl.verify().context("liste refusée (signature ?)")?;
                println!(
                    "{} — éditeur {} — seq {} — {} CID(s), {} clé(s) — {}",
                    dl.name,
                    dl.issuer_peer_id()?,
                    dl.seq,
                    dl.entries.len(),
                    dl.key_entries.len(),
                    dl.updated
                );
            }
        },
        Cmd::Bootstraps { add } => {
            let node = build_node(&cli.data_dir).await?;
            if let Some(addr) = add {
                let addr = addr.parse().context("multiaddr invalide")?;
                node.add_bootstrap(addr).await?;
            }
            let bootstraps = node.bootstraps();
            if bootstraps.is_empty() {
                println!("(aucun bootstrap connu — voir bootstrap/README.md)");
            } else {
                for b in bootstraps {
                    println!("{b}");
                }
            }
        }
        Cmd::SeedWatched { set } => {
            let node = build_node(&cli.data_dir).await?;
            if let Some(value) = set {
                let enabled = match value.to_lowercase().as_str() {
                    "on" => true,
                    "off" => false,
                    other => anyhow::bail!("valeur invalide pour --set: {other} (attendu on|off)"),
                };
                node.set_seed_watched(enabled)?;
            }
            let state = if node.seed_watched() {
                "activé"
            } else {
                "désactivé"
            };
            println!("seed de ce que je regarde : {state}");
        }
    }
    Ok(())
}

/// Horodatage RFC 3339 courant (UTC), pour les métadonnées de liste signée.
fn rfc3339_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Reconstruit un HLS en retentant le temps que le réseau converge.
async fn fetch_hls_with_retry(node: &Node, manifest: Cid, out: &Path) -> Result<PathBuf> {
    let deadline = std::time::Duration::from_secs(60);
    let start = std::time::Instant::now();
    loop {
        match node.fetch_hls(manifest, out).await {
            Ok(p) => return Ok(p),
            Err(e) if start.elapsed() < deadline => {
                tracing::debug!("fetch-hls en attente ({e}) — nouvelle tentative");
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Ouvre une session de lecture en retentant le temps que le réseau converge.
async fn open_stream_with_retry(
    node: &Node,
    manifest: Cid,
) -> Result<champinium_core::StreamSessionInfo> {
    let deadline = std::time::Duration::from_secs(60);
    let start = std::time::Instant::now();
    loop {
        match node.open_stream(manifest).await {
            Ok(i) => return Ok(i),
            Err(e) if start.elapsed() < deadline => {
                tracing::debug!("stream en attente ({e}) — nouvelle tentative");
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// How long `serve`, `add` and `ingest` look for this node's own last feed on the network when
/// it is not on disk.
const OWN_FEED_WAIT: Duration = Duration::from_secs(10);

/// Entries of the last feed signed by this node, empty if it never published.
///
/// The core keeps that feed on disk. When it is missing (data directory created before it was
/// saved, damaged file), it is looked up on the network for `wait`, then this fails: going on
/// would sign "undeclared" over provenance that was already declared. `allow_unknown` is the
/// explicit way out when no peer has the feed any more. Content blocked since is left out.
async fn known_own_entries(
    node: &Node,
    wait: Duration,
    allow_unknown: bool,
) -> Result<Vec<FeedEntry>> {
    let me = node.peer_id();
    let mut feed = node.own_feed();
    if matches!(feed, Err(CoreError::OwnFeedUnknown { .. })) {
        eprintln!("last feed of this node not found on disk, looking for it on the network...");
        node.bootstrap().await?;
        let start = std::time::Instant::now();
        loop {
            if let Err(e) = node.fetch_feed(me).await {
                tracing::debug!("own feed lookup: {e}");
            }
            feed = node.own_feed();
            if feed.is_ok() || start.elapsed() >= wait {
                break;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
    let entries = match feed {
        Ok(feed) => feed.map(|f| f.entries).unwrap_or_default(),
        Err(CoreError::OwnFeedUnknown { seq }) if allow_unknown => {
            eprintln!("last feed (seq {seq}) not found, its declarations are lost");
            Vec::new()
        }
        Err(e @ CoreError::OwnFeedUnknown { .. }) => {
            return Err(e).with_context(|| {
                format!(
                    "refusing to publish: what this node already declared (provenance, titles, \
                     tags) would be overwritten. Recover its feed from a peer that has it with \
                     `fetch-feed --issuer {me} --peer <multiaddr>`, or pass \
                     --allow-unknown-feed to `add` or `ingest` to start over without it"
                )
            });
        }
        Err(e) => return Err(e.into()),
    };
    Ok(entries
        .into_iter()
        .filter(|e| e.cid.parse().is_ok_and(|cid| !node.is_blocked(&cid)))
        .collect())
}

/// Feed entries for `cids`, reusing what this node already declared (title, tags, provenance)
/// for each of them. Only a CID absent from `known` becomes "undeclared".
fn entries_for(known: &[FeedEntry], cids: &[Cid]) -> Vec<FeedEntry> {
    let by_cid: HashMap<&str, &FeedEntry> = known.iter().map(|e| (e.cid.as_str(), e)).collect();
    cids.iter()
        .map(|cid| {
            let key = cid.to_string();
            match by_cid.get(key.as_str()) {
                Some(entry) => (*entry).clone(),
                None => FeedEntry::undeclared(key, String::new(), Vec::new()),
            }
        })
        .collect()
}

/// `known` plus `entry`, which replaces an earlier declaration of the same content.
fn with_entry(mut known: Vec<FeedEntry>, entry: FeedEntry) -> Vec<FeedEntry> {
    known.retain(|e| e.cid != entry.cid);
    known.push(entry);
    known
}

/// Rediffuse périodiquement un feed avec métadonnées (titre/tags/provenance).
fn spawn_feed_republisher_with(node: Node, entries: Vec<champinium_core::feed::FeedEntry>) {
    if entries.is_empty() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let _ = node.publish_feed_with(&entries).await;
        }
    });
}

/// Message d'une liste de signalements vide : distingue « rien du tout » (avec
/// `--all`) de « rien qu'une clé de confiance ait signalé » (par défaut).
fn empty_reports_message(all: bool, nothing_at_all: &'static str) -> &'static str {
    if all {
        nothing_at_all
    } else {
        "aucun signalement d'une clé de confiance (voir --all)"
    }
}

fn parse_provenance_mode(s: &str) -> Result<champinium_core::feed::ProvenanceMode, String> {
    champinium_core::feed::ProvenanceMode::parse(s).ok_or_else(|| {
        format!(
            "provenance invalide '{s}' (attendu : generated | assisted | captured | undeclared)"
        )
    })
}

/// Préfixe court d'affichage d'un mode de provenance.
fn provenance_label(p: &champinium_core::feed::Provenance) -> String {
    use champinium_core::feed::ProvenanceMode as M;
    let mode = match p.mode {
        M::Generated => "IA",
        M::Assisted => "IA assistée",
        M::Captured => "capturé",
        M::Undeclared => "non déclaré",
    };
    if p.tools.is_empty() {
        format!("[{mode}]")
    } else {
        format!("[{mode} · {}]", p.tools.join(", "))
    }
}

/// Affiche des résultats de recherche.
fn print_hits(hits: &[champinium_core::catalog::SearchHit]) {
    if hits.is_empty() {
        println!("aucun résultat");
        return;
    }
    for h in hits {
        let title = if h.title.is_empty() {
            "(sans titre)"
        } else {
            &h.title
        };
        println!(
            "{} {title} — {} (créateur {}) [{}]",
            provenance_label(&h.provenance),
            h.cid,
            h.issuer,
            h.tags.join(", ")
        );
    }
}

/// Recherche par tag en retentant le temps que le réseau converge.
async fn search_tag_with_retry(
    node: &Node,
    tag: &str,
) -> Result<Vec<champinium_core::catalog::SearchHit>> {
    let deadline = std::time::Duration::from_secs(20);
    let start = std::time::Instant::now();
    loop {
        let hits = node.search_tag(tag).await?;
        if !hits.is_empty() || start.elapsed() >= deadline {
            return Ok(hits);
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}

/// Récupère un bloc en retentant le temps que la connexion et Kademlia
/// convergent. `root` : indice de racine (annonce par racine, ADR 0012) —
/// CID du manifeste quand `cid` est l'un de ses segments, `None` sinon.
async fn fetch_with_retry(node: &Node, cid: Cid, root: Option<Cid>) -> Result<Vec<u8>> {
    let deadline = std::time::Duration::from_secs(20);
    let start = std::time::Instant::now();
    loop {
        match node.get_from(cid, root).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) if start.elapsed() < deadline => {
                tracing::debug!("get en attente ({e}) — nouvelle tentative");
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Récupère un feed via la DHT en retentant le temps que le réseau converge.
async fn fetch_feed_with_retry(
    node: &Node,
    issuer: champinium_core::PeerId,
) -> Result<Option<champinium_core::Feed>> {
    let deadline = std::time::Duration::from_secs(20);
    let start = std::time::Instant::now();
    loop {
        if let Some(feed) = node.fetch_feed(issuer).await? {
            return Ok(Some(feed));
        }
        if start.elapsed() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
}

async fn build_node(data_dir: &Path) -> Result<Node> {
    Ok(Node::open(data_dir).await?)
}

async fn connect_peer(node: &Node, peer: &str) -> Result<()> {
    let (pid, base) = split_peer_id(peer.parse().context("multiaddr de pair invalide")?)?;
    node.add_address(pid, base.clone()).await?;
    node.dial(base).await?;
    Ok(())
}

async fn connect_bootstraps(node: &Node, bootstraps: &[String]) -> Result<()> {
    for b in bootstraps {
        connect_peer(node, b).await?;
    }
    Ok(())
}

fn print_identity(node: &Node, addr: &champinium_core::Multiaddr) {
    println!("PeerId: {}", node.peer_id());
    println!("Adresse: {addr}/p2p/{}", node.peer_id());
}

#[cfg(test)]
mod tests {
    use super::*;
    use champinium_core::content::cid_for;
    use champinium_core::feed::{Provenance, ProvenanceMode};

    const SHORT: Duration = Duration::from_millis(50);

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

    fn titles(entries: &[FeedEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.title.as_str()).collect()
    }

    /// `add` in a new process, without any peer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn declarations_are_reused_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        node.publish_feed_with(&[declared("a")]).await.unwrap();
        drop(node);

        let node = Node::open_isolated(dir.path()).await.unwrap();
        let known = known_own_entries(&node, SHORT, false).await.unwrap();
        let entries = entries_for(&known, &[cid_for(b"a"), cid_for(b"new")]);
        assert_eq!(titles(&entries), ["a", ""]);
        assert_eq!(entries[0].tags, ["demo"]);
        assert_eq!(entries[0].provenance, declared("a").provenance);
        assert_eq!(entries[1].provenance, Provenance::undeclared());
    }

    /// Data directory created before the feed was saved: `.feed_seq` alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_feed_is_refused_unless_explicitly_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        assert!(known_own_entries(&node, SHORT, false)
            .await
            .expect("a node that never published is not refused")
            .is_empty());
        drop(node);

        std::fs::write(dir.path().join("blocks/.feed_seq"), "4").unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        let error = known_own_entries(&node, SHORT, false)
            .await
            .expect_err("signed over declarations it cannot see");
        let message = format!("{error:#}");
        assert!(message.contains("fetch-feed"), "{message}");
        assert!(message.contains("--allow-unknown-feed"), "{message}");
        assert!(known_own_entries(&node, SHORT, true)
            .await
            .unwrap()
            .is_empty());
    }

    /// The override is about a lost feed, not about moderation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocked_key_is_refused_even_with_the_override() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        node.publish_feed_with(&[declared("a")]).await.unwrap();
        node.block_channel(node.peer_id()).await.unwrap();
        assert!(known_own_entries(&node, SHORT, true).await.is_err());
    }

    /// Entries taken from the saved feed go through the denylist again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn content_blocked_since_is_not_published_again() {
        let dir = tempfile::tempdir().unwrap();
        let node = Node::open_isolated(dir.path()).await.unwrap();
        node.publish_feed_with(&[declared("a"), declared("b")])
            .await
            .unwrap();
        let editor = load_or_generate(dir.path().join("editor.key")).unwrap();
        let list =
            Denylist::build_signed("t", &rfc3339_now(), &editor, 1, &[cid_for(b"a")], &[]).unwrap();
        node.subscribe_denylist(&list).await.unwrap();
        let known = known_own_entries(&node, SHORT, false).await.unwrap();
        assert_eq!(titles(&known), ["b"]);
    }

    /// `ingest` publishes one content, but must not drop the others from the feed.
    #[test]
    fn ingest_keeps_earlier_declarations() {
        let known = vec![declared("a"), declared("b")];
        let entries = with_entry(known.clone(), declared("c"));
        assert_eq!(titles(&entries), ["a", "b", "c"]);

        // The same content ingested again: the new declaration wins, once.
        let mut again = declared("a");
        again.title = "a, second take".into();
        let entries = with_entry(known, again);
        assert_eq!(titles(&entries), ["b", "a, second take"]);
    }
}
