# Champinium — contrat FFI (surface UniFFI)

Tableau exhaustif de la surface UniFFI du noyau. Règle de coordination et
protocole de changement de contrat : [`AGENTS.md`](../AGENTS.md).

## Contrat actuel — v15 (`CONTRACT_VERSION = 15`)

> v1 → v2 : ajout de `subscribe_denylist(json) -> u64` sur `ChampiniumNode`
> (modération fédérée activable depuis les fronts). Purement additif.
>
> v2 → v3 : **`FfiError` typé** (variantes `Moderated`, `Network`, `NotFound`,
> `InvalidInput`, `Internal` — les fronts branchent une UX par catégorie ;
> rupture : l'erreur n'est plus une chaîne aplatie) + **callback interface
> `CatalogListener`** (`on_catalog_updated()`) enregistrée via
> `set_catalog_listener(listener)` (async) — remplace le délai gossip codé en
> dur dans les fronts par un rafraîchissement réactif du catalogue.
>
> v3 → v4 : **recherche décentralisée**. Records `FfiContentItem { cid, title,
> tags }` et `FfiSearchHit { issuer, cid, title, tags }` ; `FfiCatalogEntry`
> gagne `items` (contenus enrichis — rupture pour qui construit le record) ;
> `publish_feed_with(items)` (async — feed v2 à métadonnées signées + annonce
> des tags dans la DHT), `search(query)` (sync — index local, ne couvre que ce
> que le nœud a vu passer), `search_tag(tag)` (async — découverte par tag via
> la DHT, feeds signés vérifiés).
>
> v4 → v5 : **channels**. Record `FfiChannelProfile { name, description,
> avatar_cid }` ; `FfiCatalogEntry` gagne `channel` (rupture pour qui construit
> le record) ; `set_channel_profile(profile)` (async — persiste et republie le
> feed courant), `channel_profile()` (sync). Côté fil : schéma unique
> `champinium-feed/v3` (bloc channel signé), formats v1/v2 supprimés.
>
> v5 → v6 : **abonnements**. Abonnements = **état local privé, jamais publié**
> sur le réseau. `subscribe_channel(link_or_peer_id)` (async — persiste
> immédiatement puis déclenche un fetch immédiat en tâche de fond ; accepte un
> lien `champinium://channel/<clé>` OU un PeerId nu, entrée invalide →
> `InvalidInput`), `unsubscribe_channel(peer_id)` (async), `subscriptions()`
> (sync — PeerIds triés), `catalog_subscribed()` (sync — catalogue restreint
> aux émetteurs souscrits), `channel_link(peer_id)` (sync — pour le bouton
> « copier le lien de mon channel »). Purement additif.
>
> v6 → v7 : **seed proactif — quota, stats, pins** (spec channels lot c,
> surface FFI). `seed_quota() -> u64` (sync), `set_seed_quota(bytes)`
> (async — persiste puis réveille la boucle de seed), `storage_stats() ->
> FfiStorageStats { used_bytes, quota_bytes }` (sync), `pin_content
> (manifest_cid)` / `unpin_content(manifest_cid)` (async, CID invalide →
> `InvalidInput` — épingle/dé-épingle, exempte ou remet évictable sous quota) ;
> `FfiCatalogEntry` gagne `seeded_count`, `total_count` (couverture du seed
> proactif sur le feed courant de l'émetteur) et `pinned` (manifestes épinglés
> de ce feed) — rupture pour qui construit le record. Callback interface
> **`SeedListener`** (`on_seed_updated()`), enregistrée via
> `set_seed_listener(listener)` (async — même patron que `CatalogListener`) :
> notifie tout changement effectif du seed proactif (publication nouvellement
> seedée, éviction, purge au désabonnement).
>
> v7 → v8 : **blocage local de channel** (spec channels lot d, tâche 3).
> `block_channel(link_or_peer_id)` (async — même tolérance d'entrée que
> `subscribe_channel` : lien `champinium://channel/<clé>` OU PeerId nu, entrée
> invalide → `InvalidInput` ; désabonne si souscrit, purge catalogue/SeedIndex/
> blockstore — **pins compris** — de ce qui était attribué à l'émetteur),
> `unblock_channel(peer_id)` (async — retire la préférence ; rien n'est
> retéléchargé automatiquement, le contenu revient naturellement au prochain
> feed reçu), `blocked_channels() -> Vec<String>` (sync — PeerIds triés). Le
> blocage local est un **état strictement privé de ce nœud, jamais publié** sur
> le réseau (aucun rapport, aucun record signé — contrairement au blocage par
> denylist fédérée, qui reste un choix partagé). `subscribe_channel` visant un
> émetteur bloqué (localement OU par denylist) renvoie désormais
> `FfiError::Moderated` (et non plus `InvalidInput` — correction du mapping
> `CoreError::Moderated → FfiError::Moderated`, distinct de
> `CoreError::Moderation`, réservée aux erreurs de format/signature des
> denylists elles-mêmes). Purement additif côté surface (la correction du
> mapping d'erreur est un changement de comportement, pas de signature).
>
> v8 → v9 : **aperçu de channel** : `resolve_channel(lien|PeerId)` →
> `FfiChannelPreview` ; l'abonnement reste `subscribe_channel` v6 — aucune
> action nouvelle. `resolve_channel(link_or_peer_id)` (async — même tolérance
> d'entrée que `subscribe_channel`/`block_channel` : lien
> `champinium://channel/<clé>` OU PeerId nu, entrée invalide →
> `InvalidInput` ; catalogue d'abord, sinon DHT ; émetteur introuvable →
> `NotFound` ; un émetteur bloqué localement reste résolvable,
> `blocked = true`). Record `FfiChannelPreview { peer_id, name, description,
> avatar_cid, items, subscribed, blocked }` (identité de channel aplatie,
> comme `FfiCatalogEntry`). Purement additif.
>
> v9 → v10 : **débrayage du repli de récupération froide** (lot CS-b).
> `cold_retrieval_enabled() -> bool` (sync — le repli froid est-il actif ?
> défaut vrai) et `set_cold_retrieval(enabled)` (sync — persiste le choix dans
> le dotfile `.cold_enabled`). **Exposées inconditionnellement** : la surface
> est identique que le binaire soit compilé avec la feature cargo
> `cold-storage` ou non (le réglage est un booléen persisté ; seul l'effet
> réseau réel — l'appel à une gateway d'archive — dépend de la feature). Les
> fronts affichent une case « Récupération d'archive froide » dans les réglages
> de seed. Purement additif.
>
> v10 → v11 : **lecture progressive** (spec 2026-09-05). **Retrait** de
> `fetch_hls` (rupture : le téléchargement complet reste au CLI, `fetch-hls`,
> comme export hors ligne). `open_stream(manifest_cid) -> FfiStreamSession
> { id, url, total_segments }` (async — récupère le manifeste, `Moderated`/
> `NotFound` sortent ici ; `url` = playlist HLS VOD servie sur
> `127.0.0.1`, à passer telle quelle au lecteur natif, seek libre),
> `close_stream(id)` (async, idempotent — arrête le serveur, purge le cache de
> session), `stream_status(id) -> FfiStreamStatus { fetched_segments,
> total_segments, failed_reason }` (sync ; inconnu → `NotFound`), callback
> interface **`StreamListener`** (`on_stream_updated(id)`) via
> `set_stream_listener(listener)` (async). Politique de stockage inchangée :
> `Seed` si channel souscrit, `Stream` sinon.
>
> v11 → v12 : **provenance déclarée** (feed `champinium-feed/v4`, ADR 0010).
> Enum `FfiProvenanceMode { Generated, Assisted, Captured, Undeclared }`,
> record `FfiProvenance { mode, tools }` ; `FfiContentItem` et `FfiSearchHit`
> gagnent `provenance` (rupture pour qui construit le record) —
> `FfiCatalogEntry.items` et `FfiChannelPreview.items` en héritent.
> **Retrait** de `publish_feed(cids)` : une entrée sans déclaration n'est plus
> valide, `publish_feed_with(items)` est l'unique chemin de publication.
> `search(query)` et `search_tag(tag)` matchent aussi les outils déclarés ;
> les outils sont annoncés dans la DHT sous le même préfixe que les tags.
> Une déclaration est une **affirmation signée du publieur**, pas une preuve.
>
> v12 → v13 : **listes de modération distribuées** (ADR 0011). **Retrait** de
> `subscribe_denylist(json)` : une liste ne se souscrit plus par fichier mais
> par **éditeur** (clé), récupérée dans la DHT et suivie. Record
> `FfiDenylistSource { peer_id, name, seq, entry_count, key_count, updated,
> locked, fetched }` ; `denylist_sources()` (sync — l'éditeur projet, verrouillé,
> toujours présent), `subscribe_denylist_issuer(link_or_peer_id)` (async —
> `champinium://denylist/<peerid>` ou PeerId nu), `unsubscribe_denylist_issuer
> (peer_id)` (async — `InvalidInput` sur l'éditeur projet), `denylist_link
> (peer_id)` (sync), callback interface **`ModerationListener`**
> (`on_moderation_updated()`) via `set_moderation_listener(listener)` (async).
>
> v13 → v14 : **découverte initiale** (ADR 0013). `bootstrap() -> u32`
> (async — compose vers tous les bootstraps connus, best-effort, un dial
> refusé n'est pas propagé, puis peuple la table de routage Kademlia ;
> renvoie le nombre de bootstraps **dont le dial a été accepté** — la
> connexion n'est pas garantie —, `0` si la liste est vide),
> `connected_peers() -> u32` (async — nombre de pairs actuellement
> connectés), `bootstraps() -> Vec<String>` (sync — bootstraps connus,
> compilés ∪ persistés par l'utilisateur), `add_bootstrap(multiaddr)`
> (async — ajoute un bootstrap persisté ; `multiaddr` sans composant
> `/p2p/<peerid>`, ou borne de `MAX_BOOTSTRAPS` atteinte (sur l'union
> dédupliquée — une adresse déjà connue est acceptée sans consommer de
> marge) → `InvalidInput`, pas `Network` : le noyau le reporte en
> `CoreError::Network`, remappé explicitement côté FFI), `mdns_enabled() ->
> bool` (sync — la découverte mDNS locale est-elle active ? défaut vrai pour
> un nœud ouvert via `Node::open`/`open_node`, c'est-à-dire les fronts et le
> CLI ; défaut faux pour `champinium-seed`/`champinium-bootstrap`, qui
> passent par `Node::new` et n'activent mDNS que si `.mdns_enabled` dit
> explicitement `true`) et `set_mdns(enabled)` (sync — persiste le choix ;
> **n'a d'effet qu'au prochain démarrage**, le socket multicast n'étant
> ouvert/fermé qu'à la construction du swarm). Purement additif.
>
> v14 → v15 : **persistance de la longue traîne**. `seed_watched() -> bool`
> (sync — le seed de ce que l'utilisateur regarde, hors abonnement, est-il
> actif ? défaut faux, persisté) et `set_seed_watched(enabled)` (sync —
> active/désactive ; effet **immédiat** sur les prochaines lectures ; ce qui
> est retenu vit sous le **même quota** que les abonnements et en est évincé
> **en premier**, jamais épinglé, et n'entre à l'index que si l'émetteur est
> identifié au catalogue). Purement additif.

Fonctions libres (smoke test async, conservées de v0) :

| Fonction (Rust) | Swift | C# | Sémantique |
|---|---|---|---|
| `core_version() -> String` | `coreVersion()` | `CoreVersion()` | version du paquet noyau |
| `contract_version() -> u32` | `contractVersion()` | `ContractVersion()` | version de la surface de contrat |
| `core_handshake(client) -> String` (**async**) | `coreHandshake(_:) async` | `CoreHandshake(...)` | coup de sonde async (risque #1) |
| `open_node(data_dir) -> ChampiniumNode` (**async**) | `openNode(_:) async` | `OpenNode(...)` | ouvre/crée un nœud (modération par défaut active) |

Objet **`ChampiniumNode`** (méthodes) :

| Méthode (Rust) | Type | Sémantique |
|---|---|---|
| `peer_id() -> String` | sync | PeerId du nœud |
| `catalog() -> Vec<FfiCatalogEntry>` | sync | catalogue reconstruit (instantané) |
| `listen(addr) -> String` | **async** | écoute, renvoie l'adresse liée |
| `connect(peer) -> ()` | **async** | se connecte à `/…/p2p/<id>` |
| `ingest_file(path) -> String` | **async** | ffmpeg → HLS, renvoie le CID du manifeste |
| `set_catalog_listener(listener) -> ()` | **async** | enregistre un `CatalogListener` (rafraîchissement réactif) |
| `publish_feed_with(items) -> ()` | **async** | publie un feed v4 (titre/tags/provenance signés) + annonce tags et outils DHT |
| `search(query) -> Vec<FfiSearchHit>` | sync | recherche locale (titres, tags et outils du catalogue reconstruit) |
| `search_tag(tag) -> Vec<FfiSearchHit>` | **async** | découverte par tag via la DHT (hors gossip) — matche aussi les outils déclarés |
| `set_channel_profile(profile) -> ()` | **async** | définit le profil de channel : persiste et republie le feed courant |
| `channel_profile() -> FfiChannelProfile` | sync | profil de channel courant de ce nœud |
| `subscribe_channel(link_or_peer_id) -> ()` | **async** | s'abonne (lien ou PeerId nu) : persiste + fetch immédiat en tâche de fond |
| `unsubscribe_channel(peer_id) -> ()` | **async** | se désabonne d'un émetteur |
| `subscriptions() -> Vec<String>` | sync | abonnements courants (PeerIds triés) |
| `catalog_subscribed() -> Vec<FfiCatalogEntry>` | sync | catalogue restreint aux émetteurs souscrits |
| `channel_link(peer_id) -> String` | sync | lien partageable `champinium://channel/<peerid>` |
| `seed_quota() -> u64` | sync | quota de seed courant (octets) |
| `storage_stats() -> FfiStorageStats` | sync | `(used_bytes, quota_bytes)` du seed proactif |
| `set_seed_quota(bytes) -> ()` | **async** | définit le quota, persiste, réveille la boucle de seed |
| `pin_content(manifest_cid) -> ()` | **async** | épingle un manifeste (jamais évincé sous quota) |
| `unpin_content(manifest_cid) -> ()` | **async** | retire l'épinglage (redevient évictable) |
| `set_seed_listener(listener) -> ()` | **async** | enregistre un `SeedListener` (rafraîchissement réactif du seed) |
| `block_channel(link_or_peer_id) -> ()` | **async** | bloque un émetteur localement (lien ou PeerId nu) : désabonne, purge catalogue/SeedIndex/blockstore (pins compris) |
| `unblock_channel(peer_id) -> ()` | **async** | débloque un émetteur ; rien de retéléchargé automatiquement |
| `blocked_channels() -> Vec<String>` | sync | channels bloqués localement (PeerIds triés) |
| `resolve_channel(link_or_peer_id) -> FfiChannelPreview` | **async** | aperçu d'un channel par lien ou PeerId nu (catalogue d'abord, sinon DHT) |
| `cold_retrieval_enabled() -> bool` | sync | le repli de récupération froide est-il actif ? (défaut vrai, persisté) |
| `set_cold_retrieval(enabled) -> ()` | sync | débraye le repli froid, persiste (`.cold_enabled`) ; surface identique avec ou sans la feature `cold-storage` |
| `open_stream(manifest_cid) -> FfiStreamSession` | **async** | ouvre une session de lecture progressive, renvoie l'URL HLS locale |
| `close_stream(id) -> ()` | **async** | ferme la session (idempotent) |
| `stream_status(id) -> FfiStreamStatus` | sync | progression / échec de la session |
| `set_stream_listener(listener) -> ()` | **async** | enregistre un `StreamListener` |
| `denylist_sources() -> Vec<FfiDenylistSource>` | sync | éditeurs de denylist souscrits (éditeur projet en premier, verrouillé) avec leur dernier instantané connu |
| `denylist_link(peer_id) -> String` | sync | lien partageable `champinium://denylist/<peerid>` |
| `subscribe_denylist_issuer(link_or_peer_id) -> ()` | **async** | s'abonne à un éditeur de denylist (lien ou PeerId nu) : persiste + fetch immédiat en tâche de fond |
| `unsubscribe_denylist_issuer(peer_id) -> ()` | **async** | se désabonne d'un éditeur de denylist ; `InvalidInput` sur l'éditeur projet |
| `set_moderation_listener(listener) -> ()` | **async** | enregistre un `ModerationListener` (rafraîchissement réactif de la modération) |
| `bootstrap() -> u32` | **async** | compose vers tous les bootstraps connus (best-effort), peuple la table de routage ; renvoie le nombre de dials **acceptés** (pas de connexions établies), `0` si liste vide |
| `connected_peers() -> u32` | **async** | nombre de pairs actuellement connectés |
| `bootstraps() -> Vec<String>` | sync | bootstraps connus (compilés ∪ persistés) |
| `add_bootstrap(multiaddr) -> ()` | **async** | ajoute un bootstrap persisté ; sans `/p2p/<peerid>` ou borne atteinte (union dédupliquée) → `InvalidInput` |
| `mdns_enabled() -> bool` | sync | la découverte mDNS locale est-elle active ? (défaut vrai pour `Node::open` — fronts, CLI — seulement ; faux sinon sauf `.mdns_enabled` explicite) |
| `set_mdns(enabled) -> ()` | sync | active/désactive mDNS, persisté ; effet au **prochain démarrage** seulement |
| `seed_watched() -> bool` | sync | le seed de ce que l'utilisateur regarde (hors abonnement) est-il actif ? (défaut faux, persisté) |
| `set_seed_watched(enabled) -> ()` | sync | active/désactive ; sous le même quota que les abonnements, évincé avant eux, jamais épinglé ; effet immédiat sur les prochaines lectures |

Records `FfiCatalogEntry { issuer, seq, cids, items, channel, seeded_count,
total_count, pinned }`, `FfiContentItem { cid, title, tags }`,
`FfiSearchHit { issuer, cid, title, tags }`,
`FfiChannelProfile { name, description, avatar_cid }`,
`FfiStorageStats { used_bytes, quota_bytes }`,
`FfiChannelPreview { peer_id, name, description, avatar_cid, items,
subscribed, blocked }`.
Erreur **`FfiError` typée**
(`Moderated` / `Network` / `NotFound` / `InvalidInput` / `Internal`, chacune avec
`msg`). Callback interfaces **`CatalogListener`** (`on_catalog_updated()`) et
**`SeedListener`** (`on_seed_updated()`) : rappelées hors du thread UI, le front
re-dispatche puis relit `catalog()` / `storage_stats()`.
Validé : bindings Swift **et** C# générés pour toute cette surface (objet + async).
