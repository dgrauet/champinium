# AGENTS.md — Champinium

Plateforme de partage P2P de contenu à provenance déclarée (vidéo, image,
audio) : chaque publication dit, signée par son créateur, si elle est générée
par IA, assistée, capturée ou non déclarée — une affirmation, pas une preuve
(ADR 0010). UX esprit Popcorn Time ; architecture à l'opposé : **natif, pas
Electron ; décentralisé jusque dans la découverte, pas d'API centrale.**

> Ce fichier est lu par tous les agents de code (`CLAUDE.md` en est un lien).
> État d'avancement détaillé : [`docs/status.md`](docs/status.md). Tableau du
> contrat FFI : [`docs/ffi-contract.md`](docs/ffi-contract.md). Le spec
> d'architecture initial est un artefact de design local, hors repo.

## Principes directeurs NON négociables

1. **Natif intégral, 3 OS.** Pas de webview / Electron / Tauri.
   macOS = Swift/SwiftUI · Windows = C#/WinUI 3 · Linux = GTK4 (gtk-rs).
2. **Décentralisé & stateless au maximum.** Aucun composant central obligatoire :
   pas de DB serveur, pas d'API stateful, pas de stockage qu'on possède. Tout état
   vit dans le réseau ou en cache local. Bootstrap & relay résiduels = SANS ÉTAT,
   multipliables trivialement par n'importe qui.

## Architecture : noyau Rust partagé + 3 fronts natifs

Toute la logique vit dans **`crates/champinium-core`** (Rust, tokio/libp2p),
exposée aux UI via **UniFFI**. Le ×3 ne touche QUE la présentation — **aucune
logique métier dans les fronts.**

- **P2P** : rust-libp2p (TCP/QUIC) — Kademlia (provider records de racines,
  protocole dédié), gossipsub, bitswap, relay-v2 + DCUtR, identify/ping.
- **Discovery** : provider records Kademlia par racine (qui détient quel
  manifeste/CID de tag — pas chaque segment, voir ADR 0012).
- **Feeds** : records gossip signés (primaire) + IPNS durable (différé post-MVP).
- **Catalogue** : CRDT *maison* reconstruit localement par écoute gossipsub.
- **Stockage** : content-addressed (CID) + cache LRU local.
- **Identité** : Ed25519 → PeerID/DID. Tout contenu et tout feed est SIGNÉ.
- **Lecture** : native par OS — AVPlayer / Media Foundation / GStreamer (pas de hls.js).
- **Modération** : moteur côté nœud, deux checkpoints, denylists signées (voir plus bas).

## Bindings

- Source unique de vérité = `champinium-core`. Bindings **générés au build**
  (jamais commités, voir `.gitignore`).
- Swift : UniFFI → XCFramework. C# : `uniffi-bindgen-cs`. Linux/GTK : consomme le
  crate Rust directement (pas de FFI).
- ⚠️ **Async via FFI = risque technique #1.** Toute fonction async ou stream
  d'événements exposée doit être prototypée et testée TÔT vers Swift ET C#.

## Conventions par langage

- **Rust (core, cli, bootstrap, relay, GTK)** : edition 2021, `cargo fmt` +
  `cargo clippy -- -D warnings` propres avant commit. Erreurs via `thiserror`/
  `anyhow` (jamais d'`unwrap()` sur chemin réseau). Async = tokio. Types exposés
  via UniFFI annotés `#[uniffi::export]` / `#[derive(uniffi::*)]`.
- **Swift (macOS)** : SwiftUI, pas de logique métier (délègue au core). `swiftformat` (config apps/macos/.swiftformat, lint en CI).
- **C# (Windows)** : WinUI 3, MVVM léger, async/await sur les fns du core.
- **Tout front** : si tu écris de la logique non-présentation dans un front,
  c'est un bug d'architecture — remonte-la dans le core.

## Modération — garde-fou OBLIGATOIRE (ne pas désactiver)

La suppression centrale est impossible par construction → modération côté nœud,
**active par défaut** :
- **Checkpoint #1 (ingestion locale)** : hash-match vs bases connues → refus si match.
- **Checkpoint #2 (réception, AVANT tout reseed)** : hash-match + denylists signées
  souscrites → DROP, pas de reseed, signalement P2P. S'applique quelle que soit la
  source (l'interop IPFS public expose à du contenu de pairs non-Champinium).
- **Clé projet compilée, liste récupérée par le réseau** (ADR 0011) : le
  binaire n'embarque qu'une **ancre de confiance** (`deny/project.issuer`, le
  PeerId de l'éditeur de la liste projet), non retirable et non désactivable ;
  la liste signée elle-même est un record DHT (`champinium-denylist/v3`,
  `seq` signé, LWW) récupéré et mis à jour sans nouvelle release. Modèle
  fédéré (subjectif par nœud) au-delà de l'éditeur projet.

## Risques classés

1. **Persistance** — contenu sans seeder disparaît. Mitigation : seed proactif
   des abonnés (chaque abonné retient et resert ce qu'il suit, sous quota,
   éviction à deux étages) + seed opt-in de ce que je regarde, hors abonnement
   (`seed_watched`, ADR 0014) + pins (contenu propre auto-épinglé, plus tout
   manifeste épinglé manuellement) ; maintenance (réannonce des racines +
   republication des feeds) **intégrée au nœud**, démarrée au premier
   `listen` quel que soit son porteur (front, CLI, démon), première passe dès
   qu'un premier pair est connecté (bootstrap, mDNS ou connexion manuelle) —
   jamais de passe ni de log de succès sans pair — un nœud GUI redémarré
   resert ce qu'il détient sans qu'aucun démon tourne (ADR 0014) ; cold storage optionnel
   Arweave (ADR 0008) livré côté cœur+CLI (CS-a) derrière la feature opt-in
   `cold-storage` **en repli de récupération CID-vérifié seul** (archivage
   différé, voir « État actuel ») — voir « État actuel ».
2. **Async FFI** — async/streams tokio → Swift ET C#. Mitigé par le spike Phase 0.
3. **Modération décentralisée** — deux checkpoints, denylists signées.
4. **Recherche décentralisée non résolue** — tags DHT + index local ; limites assumées.
5. **Coûts vidéo** — cold storage opt-in (CS-a, feature `cold-storage`) livré en
   **repli de récupération seul** ; l'archivage créateur-paie (par publication
   choisie, devis affiché) reste conçu (ADR 0008) mais **différé** faute de
   crate `rsa` sans CVE.
6. **NAT traversal** — relay-v2 + DCUtR ; relays stateless multipliables.
7. **Signature multi-OS** — notarisation Apple / Authenticode / Flatpak (Phase 6).
8. **Maintenance ×3 UI** — mitigée par zéro logique dans les fronts.

## Structure de répertoires

```
crates/champinium-core/   noyau Rust partagé (UniFFI) — TOUTE la logique
crates/champinium-cli/    outil debug (Phase 1+)
infra/bootstrap/          nœud rendez-vous stateless
infra/relay/              relay NAT stateless
apps/macos/               SwiftUI (SwiftPM/Xcode)
apps/windows/             WinUI 3 (.sln, C#)
apps/linux/               GTK4 (gtk-rs)
bindings/                 généré au build (gitignoré)
deny/                     ancre de confiance de modération (clé projet compilée)
docs/                     documentation
packaging/flatpak/        manifeste Flatpak du front Linux (Phase 6)
```

## Build

`just` orchestre tout. `just build-core` compile le noyau ; `just gen-swift` /
`just gen-csharp` régénèrent les bindings ; `just check` lance fmt+clippy+tests.
Voir le `justfile` à la racine.

## État actuel

L'avancement détaillé (phases faites, en cours, réserves, dernière release)
est dans [`docs/status.md`](docs/status.md) : le lire avant de travailler sur
une phase, le mettre à jour quand elle avance.

## Règle de coordination : LE CONTRAT EST LA FRONTIÈRE UniFFI

La **surface UniFFI** du noyau (fonctions/types annotés `#[uniffi::export]` /
`#[derive(uniffi::*)]` dans `crates/champinium-core`) est le **contrat partagé**.

- Les agents UI codent **CONTRE ce contrat**, jamais contre l'implémentation.
- **Seul l'agent NOYAU** modifie la surface UniFFI. Il la **versionne**
  (`CONTRACT_VERSION` dans `lib.rs`).
- Les agents UI **ne modifient JAMAIS** le noyau. S'ils ont besoin d'une
  capacité absente, ils **ouvrent une demande de changement de contrat** (voir
  protocole plus bas) — ils ne contournent pas via du code natif ad hoc.

Le tableau exhaustif du contrat actuel est dans
[`docs/ffi-contract.md`](docs/ffi-contract.md).

## Mapping périmètre d'agent → répertoires du repo

| Agent | Répertoires possédés | SPEC |
|---|---|---|
| **NOYAU** (`rust-core`) | `crates/champinium-core/`, `crates/champinium-cli/` | [`crates/champinium-core/SPEC.md`](crates/champinium-core/SPEC.md) |
| **macOS** | `apps/macos/` | [`apps/macos/SPEC.md`](apps/macos/SPEC.md) |
| **Windows** | `apps/windows/` | [`apps/windows/SPEC.md`](apps/windows/SPEC.md) |
| **Linux** | `apps/linux/` | [`apps/linux/SPEC.md`](apps/linux/SPEC.md) |
| **INFRA & BUILD** | `infra/`, `deny/`, `justfile`, CI, packaging | [`infra/SPEC.md`](infra/SPEC.md) |

> Note : le périmètre « rust-core » du plan correspond au crate
> `crates/champinium-core` (le crate n'est pas renommé pour éviter de casser le
> câblage du workspace). `bootstrap`/`relay` vivent sous `infra/`.

## Les 5 agents

1. **AGENT NOYAU** — P2P (libp2p), DHT, stockage content-addressed, feeds signés,
   catalogue CRDT, orchestration ffmpeg, moteur de modération, identité/clés.
   **SEUL propriétaire de la surface UniFFI** ; définit et versionne le contrat.
   Responsable des tests du noyau et du prototype async-FFI précoce.
2. **AGENT macOS** — SwiftUI ; consomme les bindings Swift générés ; lecture
   AVPlayer ; agent **launchd** pour le seeding hors UI.
3. **AGENT Windows** — C#/WinUI 3 ; consomme `uniffi-bindgen-cs` ; lecture Media
   Foundation ; **Windows Service** pour le seeding hors UI.
4. **AGENT Linux** — GTK4/gtk-rs ; consomme le crate **directement** (pas de
   FFI) ; lecture GStreamer ; **systemd user service** pour le seeding hors UI.
5. **AGENT INFRA & BUILD** — bootstrap & relay **stateless** (+ doc « lance le
   tien ») ; format/publication des **denylists signées** + denylist par défaut ;
   orchestration du build (justfile : noyau → 3 jeux de bindings → 3 apps) ; CI
   multi-OS ; packaging/signature (doc).

## Garde-fous communs à TOUS les agents

- **Modération par défaut, non contournable.** Aucun agent ne produit de chemin
  de code qui contourne le hash-matching à l'ingestion ou le respect des
  denylists. **Le reseed d'un contenu matché est interdit par design.**
- **Décentralisé / stateless.** Aucun agent n'introduit de dépendance à un
  service central obligatoire au fonctionnement.
- **Frontière de contrat.** Un agent UI qui a besoin d'une nouvelle capacité
  **ouvre une demande de changement de contrat** à l'agent NOYAU ; il ne
  contourne pas via du code natif ad hoc.
- **Commits atomiques préfixés par périmètre** : `core:`, `macos:`, `win:`,
  `linux:`, `infra:`.

## Protocole de changement de contrat (versionné)

1. **Demande.** L'agent UI décrit la capacité nécessaire (signature souhaitée,
   types, sync/async) dans sa PR/issue, préfixe `contract-request:`.
2. **Conception.** L'agent NOYAU conçoit la signature, l'implémente derrière
   `#[uniffi::export]`, **incrémente `CONTRACT_VERSION`**, et ajoute une entrée
   au **tableau du contrat** dans [`docs/ffi-contract.md`](docs/ffi-contract.md)
   (le contrat vit là).
3. **Annonce.** Le commit du noyau est préfixé `core: contract vN -> vN+1` et
   liste les fonctions ajoutées/modifiées/supprimées.
4. **Régénération.** L'agent INFRA régénère les 3 jeux de bindings (`just
   gen-bindings`) ; les agents UI mettent à jour leur code contre la nouvelle
   surface.
5. **Compat.** Les fronts peuvent vérifier `contract_version()` au démarrage
   pour détecter une incompatibilité binaire.

Les bindings générés ne sont **jamais commités** (gitignorés) : la surface Rust
+ le tableau du contrat sont la seule source de vérité.

## Ordre de travail recommandé par phase

**Principe : le noyau et le contrat d'abord ; les fronts ensuite contre des
bindings générés ; l'infra en parallèle.**

- **Phase 0 (de-risking async FFI)** — NOYAU étend le contrat avec une vraie
  `async fn` + un `Stream<Event>`. INFRA câble la génération des 3 bindings dans
  le justfile/CI. Les 3 agents UI consomment le stub et affichent l'événement.
  *Sortie : un événement tokio apparaît dans les 3 fronts.*
- **Phase 1 (P2P nu)** — NOYAU (Swarm libp2p, blockstore CID, identité) +
  `champinium-cli`. INFRA : bootstrap stateless. Fronts en veille (le contrat
  P2P n'est pas encore exposé en UI).
- **Phase 2 (publication signée)** — NOYAU (ffmpeg→HLS, feeds signés, CRDT,
  checkpoint modération #1) ; INFRA : format denylist + denylist par défaut.
- **Phase 3 (MVP macOS)** — NOYAU expose le contrat catalogue+lecture ; agent
  **macOS** construit l'UI (catalogue + AVPlayer), checkpoint #2 actif.
- **Phase 4 (parité 3 OS + NAT)** — agents **Windows** & **Linux** en parallèle
  contre le même contrat ; INFRA : relay + seeding par OS (launchd/service/systemd).
- **Phases 5-6** — robustesse/modération fédérée (NOYAU+INFRA) ; packaging/
  signature (INFRA).
