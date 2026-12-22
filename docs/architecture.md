# Architecture de Champinium — le guide complet

> Public : quiconque veut comprendre comment le projet fonctionne de bout en
> bout. Les renvois pointent vers le code (chemins cliquables) et les ADRs
> (`docs/adr/`) pour les décisions. État au contrat FFI **v15** (voir
> `.release-please-manifest.json` / `CHANGELOG.md` pour la version de release
> — elle dérive, pas de version en dur ici, cf. [`status.md`](status.md)).

## 1. Ce que c'est, en une phrase

Une plateforme de partage P2P de contenu à **provenance déclarée** (vidéo
d'abord) : chaque publication dit, signée par son créateur, si elle est
générée par IA, assistée, capturée ou non déclarée — une affirmation, pas une
preuve (ADR 0010). UX de Popcorn Time (parcourir → cliquer → ça joue) et
architecture inverse : **native sur les 3 OS** (pas d'Electron) et
**décentralisée jusque dans la découverte** (pas d'API centrale, pas de base
serveur, pas de stockage qu'on possède).

Deux principes non négociables en découlent :

1. **Natif intégral ×3** — macOS = SwiftUI, Windows = WinUI 3, Linux = GTK4.
2. **Décentralisé & stateless au maximum** — tout état vit dans le réseau ou
   dans le cache local de chaque nœud. Les seules pièces « d'infrastructure »
   (bootstrap, relay) sont **sans état** et multipliables par n'importe qui.

## 2. Topologie : qui parle à qui

```
        ┌────────────┐  rendez-vous DHT   ┌────────────┐
        │ BOOTSTRAP  │◄———————————————————│   nœud A   │ (créateur)
        │ (stateless)│                    │ cli/app    │
        └────────────┘                    └─────┬──────┘
                                                │ gossipsub (feeds, rapports)
        ┌────────────┐   circuit + DCUtR       │ Kademlia (providers, records)
        │   RELAY    │◄———————┐                │ request-response (blocs)
        │ (stateless)│        │          ┌─────▼──────┐
        └────────────┘   nœud derrière   │   nœud B   │ (spectateur/seeder)
                         NAT             │  app GUI   │
                                         └────────────┘
```

- Chaque application (GUI ou CLI) embarque un **nœud complet** : il stocke,
  sert, découvre et modère. Il n'y a pas de « client » et de « serveur ».
- Le **bootstrap** ([`infra/bootstrap`](../infra/bootstrap)) n'est qu'un point
  de rendez-vous Kademlia stable (PeerId persisté) pour découvrir ses premiers
  pairs. Il ne stocke aucun bloc.
- Le **relay** ([`infra/relay`](../infra/relay)) fait de la mise en relation
  NAT (circuit relay v2) et assiste le hole punching (DCUtR) ; il ne voit pas
  le contenu en clair. Guide opérateur : [`deploy-bootstrap-relay.md`](deploy-bootstrap-relay.md).
- **Découverte automatique (ADR 0013)** : un nœud compose vers une liste de
  bootstraps compilée (`bootstrap/default.peers`, vide tant qu'aucun n'est
  publié) ∪ persistée par l'utilisateur (`Node::bootstrap()`, appelé par les
  fronts et démons après `listen`), et se découvre sans rien coller avec tout
  pair sur le même réseau local via **mDNS** (débrayable, réglage
  « Découverte sur le réseau local »). Le transport résout aussi `/dns4/`,
  `/dns6/`, `/dnsaddr/` : un bootstrap public référençable par nom d'hôte.

## 3. Le noyau Rust : toute la logique, un seul endroit

**`crates/champinium-core`** contient 100 % de la logique. Les fronts ne font
que de la présentation (c'est un garde-fou d'architecture : de la logique dans
un front est un bug). Carte des modules :

| Module | Rôle |
|---|---|
| [`content`](../crates/champinium-core/src/content.rs) | CIDv1 (raw/sha2-256, compatible IPFS), vérification octets↔CID, `push_field` (encodage signé anti-malléabilité, §5) |
| [`blockstore`](../crates/champinium-core/src/blockstore.rs) | stockage content-addressed sur disque : un fichier par CID, **écriture atomique** (tempfile+persist), intégrité vérifiée à la lecture, `remove` pour la purge de modération |
| [`identity`](../crates/champinium-core/src/identity.rs) | paire Ed25519 persistée (`node.key`, mode 0600) → PeerId |
| [`feed`](../crates/champinium-core/src/feed.rs) | feed signé d'un créateur, versionné par `seq` (LWW) ; **v3** = métadonnées titre/tags par entrée + identité de channel (nom/description/avatar) signées, v1/v2 supprimés |
| [`catalog`](../crates/champinium-core/src/catalog.rs) | CRDT maison : map last-writer-wins par émetteur, bornée (1024 émetteurs, sauf émetteurs souscrits — §6) ; recherche locale |
| [`moderation`](../crates/champinium-core/src/moderation.rs) | ancre de confiance compilée (`deny/project.issuer`, non désactivable) + denylists signées **distribuées par le réseau** (fédéré, format **v3** = CIDs **et** clés `key_entries`, `seq` signé, LWW, ADR 0011) ; blocage local privé de channel côté `Node` (§7) |
| [`report`](../crates/champinium-core/src/report.rs) | signalement P2P : rapport signé + agrégateur borné de rapporteurs distincts, **à deux étages** (de confiance = éditeurs de denylist souscrits / autres, bornes séparées, ADR 0015) |
| [`ingest`](../crates/champinium-core/src/ingest.rs) | orchestration ffmpeg → segments HLS alignés keyframes → manifeste `champinium-hls/v1` |
| [`stream`](../crates/champinium-core/src/stream) | lecture progressive : session HLS servie sur 127.0.0.1 (`scheduler` pur, `server` HTTP), `open_stream`/`close_stream`/`stream_status` |
| [`p2p`](../crates/champinium-core/src/p2p.rs) | le cœur : `Node`, la boucle d'évènements libp2p, tous les flux (§4, §6), le suivi actif des abonnements |
| [`channel_link`](../crates/champinium-core/src/channel_link.rs) | lien partageable `champinium://channel/<peerid>` d'un channel (format/parse, tolérant à un PeerId nu) |
| [`relay`](../crates/champinium-core/src/relay.rs) | serveur de relais stateless (utilisé par `infra/relay`) |
| [`paths`](../crates/champinium-core/src/paths.rs) | répertoire de données durable par OS |
| [`ffi`](../crates/champinium-core/src/ffi.rs) | la surface UniFFI = **le contrat** avec les fronts (§8) |
| [`error`](../crates/champinium-core/src/error.rs) | `CoreError` (thiserror) — mappé en erreurs typées côté FFI |

Consommateurs du noyau : [`champinium-cli`](../crates/champinium-cli) (outil
créateur/debug), [`champinium-seed`](../crates/champinium-seed) (démon de
seeding), les trois fronts, et les binaires d'infra.

## 4. Modèle d'exécution : un handle, une boucle

Le point subtil du code : `Node` n'est **pas** le swarm libp2p. C'est un
handle clonable qui parle à une **boucle d'évènements** tournant dans sa
propre tâche tokio :

```
   Node (handle, Clone)                    EventLoop (tâche tokio dédiée)
   ├─ blockstore ────────┐                 ┌──────────────────────────────┐
   ├─ catalog (Mutex) ───┼── partagés ────►│  tokio::select! {            │
   ├─ moderation (RwLock)┘                 │    cmd  = cmd_rx.recv()      │
   ├─ catalog_events (broadcast ◄──────────│    event= swarm.next()       │
   ├─ reports (Mutex)                      │  }                           │
   └─ cmd_tx ────── mpsc<Command> ────────►│  Swarm<Behaviour>            │
        Listen/Dial/Provide/GetProviders/  │   kademlia · gossipsub ·     │
        RequestBlock/PublishFeed/PutRecord/│   request-response(blocs) ·  │
        GetRecord/PeerScore/PublishReport  │   identify · ping ·          │
                                           │   relay-client · dcutr       │
                                           └──────────────────────────────┘
```

- Toute opération réseau = un `Command` envoyé avec un canal `oneshot` de
  réponse ; la boucle corrèle les réponses asynchrones du swarm (par
  `QueryId`, `ListenerId`, `OutboundRequestId`) vers le bon appelant.
- L'état applicatif (catalogue, modération, rapports) est **partagé** entre le
  handle et la boucle via `Arc<Mutex/RwLock>` — la boucle l'alimente depuis le
  réseau, le handle le lit instantanément (les getters `catalog_entries`,
  `search`, `report_count` sont synchrones).
- Le canal broadcast `catalog_events` émet un **tic fusionnable** à chaque
  changement effectif du catalogue — c'est ce qui rend les UI réactives (§8).

Comportements libp2p et leurs rôles :

| Behaviour | Sert à |
|---|---|
| **Kademlia** (mode serveur, protocole dédié `/champinium/kad/1.0.0`) | provider records de **racines** (manifestes, blocs nus, CIDs de feed/tag — pas les segments individuels, ADR 0012) + records de feed `/champinium/feed/<peerid>` ; stores **bornés** et **filtrés** (un record entrant est validé avant stockage) |
| **gossipsub** | topics `champinium/feeds/v1` et `champinium/reports/v1`, messages signés ; **validation applicative** (un message n'est relayé qu'après verdict Accept) + **peer scoring** (un émetteur d'invalide est pénalisé puis graylisté) |
| **request-response** (cbor) | transfert de blocs `/champinium/block/1.0.0` (interim — bitswap différé, ADR 0006), plafonds 64 MiB/bloc |
| **relay-client + DCUtR** | écouter/joindre via un relais et tenter le direct (NAT) |
| **identify / ping** | peuplement de la table de routage / liveness |
| **mDNS** (`Toggle`, débrayable, ADR 0013) | découverte des pairs sur le réseau local (multicast) — un pair trouvé est ajouté à la table Kademlia et composé, best-effort ; actif par défaut pour `Node::open` (fronts, CLI) seulement, `champinium-seed`/`champinium-bootstrap` (via `Node::new`) ne l'activent que si `.mdns_enabled` vaut `true` |
| **transport DNS** (`with_dns()`, feature `dns`) | résolution des multiaddrs `/dns4/`, `/dns6/`, `/dnsaddr/` au dial — pas un `Behaviour`, une couche du transport |

## 5. Les données et leurs formats

Tous les objets qui circulent sont **signés Ed25519** et leurs octets signés
utilisent un encodage **préfixé par longueur** (`push_field`) : impossible de
déplacer du contenu d'un champ à l'autre à signature constante
(anti-malléabilité, testé).

- **Bloc** : des octets adressés par leur **CID** (CIDv1 raw/sha2-256). Le CID
  EST la vérité : tout bloc reçu du réseau est vérifié contre le CID demandé
  avant usage. Un « contenu » vidéo = 1 manifeste + N segments, chacun un bloc.
- **Manifeste HLS** (`champinium-hls/v1`, JSON) : ordre + durée des segments →
  leurs CIDs. `open_stream` le sert en lecture progressive (§6) ; `fetch_hls`
  (CLI seul, ADR 0009) le retransforme en `index.m3u8` jouable localement pour
  un export hors ligne.
- **Feed** (`champinium-feed/v4`, JSON signé) : LA publication d'un créateur.
  `{schema, issuer_pubkey, seq, channel{name, description, avatar_cid},
  entries[{cid, title, tags, provenance{mode, tools}}], signature}`. Versionné
  par `seq` **monotone et persisté** (`.feed_seq` à côté des blocs : un
  créateur qui redémarre ne régresse pas, sinon le LWW des pairs l'ignorerait).
  The last signed feed is saved too (`.own_feed.json`, §9).
  Bornes vérifiées à la réception (titre ≤ 256, ≤ 16 tags). Le bloc `channel`
  porte l'identité éditoriale du créateur, signée avec le reste du feed (pas de
  canal séparé ni de confiance implicite) : nom ≤ 64, description ≤ 1024.
  `avatar_cid` est optionnel et, s'il est présent, doit être un CID valide —
  **c'est un CID comme un autre** : il traverse les mêmes checkpoints de
  modération que n'importe quel contenu (pas de contournement pour les
  avatars). Le profil courant est persisté par le créateur
  (`.channel_profile`, à côté du feed) et republié (nouveau `seq`) à chaque
  changement. Le bloc `provenance` de chaque entrée est **obligatoire**
  (ADR 0010) : `mode` ∈ `generated`/`assisted`/`captured`/`undeclared` — une
  valeur explicite, jamais un défaut injecté au parsing — et jusqu'à 8 `tools`
  en texte libre normalisé comme les tags (≤ 64 caractères chacun), signés
  avec le reste des champs (préfixe-longueur). C'est une **affirmation signée
  du publieur**, pas une vérification technique : elle prouve qui affirme, pas
  ce qui est affirmé ; la modération ne la lit pas. Les formats **v1, v2 et v3
  ont été supprimés** (zéro utilisateur en usage réel au moment de chaque
  retrait) : un feed d'un format antérieur reçu est rejeté au parsing plutôt
  que toléré en compatibilité descendante.
- **Denylist** (`champinium-denylist/v3`, JSON signé) : liste signée par son
  éditeur, versionnée par un **`seq`** signé (LWW par éditeur), portant des
  **CIDs** bloqués (`entries`) **et** des **clés** bloquées (`key_entries` —
  PeerIds d'émetteurs bannis en entier ; tout contenu de cette clé est refusé
  quel que soit son CID). Les collections sont couvertes indépendamment par la
  signature préfixée-longueur. Les formats **v2 et v1 ont été supprimés**
  (zéro-compat, comme le feed v3). Distribuée par le réseau (record DHT
  `/champinium/denylist/<peerid-éditeur>`), pas compilée — voir l'
  [ADR 0011](adr/0011-reputational-moderation.md), [`deny/README.md`](../deny/README.md)
  et §7.
- **Rapport** (`champinium-report/v1`, JSON signé) : « ce CID a été refusé par
  ma modération » — voir §7.

## 6. Les flux, de bout en bout

### Publication (créateur)

```
fichier → [modération #1] → ffmpeg (segments HLS) → blocs CID + manifeste
       → feed v4 signé { seq+1, channel, entries (provenance obligatoire) }
            ├─► catalogue local (+ tic catalog_events)
            ├─► gossipsub feeds/v1                     (live, secondes)
            ├─► DHT PUT /champinium/feed/<peerid>      (découverte hors gossip)
            └─► DHT provide /champinium/tag/<tag>      (découverte par tag)
       + provider record pour le manifeste seul (annonce par racine, ADR 0012)
```

### Découverte (spectateur) — trois chemins

1. **Gossip** : abonné au topic, le nœud vérifie chaque feed (signature,
   bornes) et l'applique au catalogue LWW → l'UI est notifiée par le tic.
2. **DHT par créateur** : `fetch_feed(peerid)` fait un GET du record, vérifie
   signature **et** correspondance émetteur↔clé (un tiers ne peut pas écraser
   le feed d'autrui : les nœuds stockeurs filtrent aussi à l'entrée).
3. **DHT par tag** : `search_tag("nature")` → providers de
   `/champinium/tag/nature` → ce sont les émetteurs eux-mêmes → `fetch_feed`
   de chacun, filtrage par tag. Un tag annoncé à tort ne coûte qu'une requête
   (le feed signé fait foi). La recherche **locale** (`search`) ne parcourt
   que le catalogue déjà reconstruit et matche **titres, tags et outils
   déclarés** — limite assumée : pas de recherche globale exhaustive sur un
   réseau décentralisé (risque #4). Les outils déclarés (`provenance.tools`,
   ADR 0010) sont annoncés dans la DHT sous le **même préfixe** que les tags
   (`/champinium/tag/<outil>`) : ils sont donc découvrables par le même
   chemin 3, sans mécanisme séparé.

### Abonnements : suivi actif d'un émetteur choisi

Au-delà des trois chemins de découverte passive ci-dessus, un nœud peut
**s'abonner** à un émetteur (`subscribe_channel(lien-ou-peerid)`) — la liste
d'abonnements est **locale, privée et jamais publiée** (fichier
`.subscriptions` à côté des blocs, comme `.channel_profile`). L'abonnement :

- persiste immédiatement, puis déclenche un **fetch immédiat** en tâche de
  fond ;
- est ensuite suivi **activement** par une boucle périodique
  (`FOLLOW_INTERVAL`) qui refait `fetch_feed` pour chaque émetteur souscrit,
  sans dépendre du gossip ni d'une action de l'utilisateur ;
- est **rechargé au démarrage** du nœud, avant le premier tour de boucle, de
  sorte qu'un redémarrage rattrape les feeds manqués pendant l'arrêt.

Un émetteur souscrit **franchit la borne anti-DoS du catalogue** (1024
émetteurs, §7) : même si le catalogue est plein, ses feeds sont toujours
appliqués — s'abonner garantit de voir ce channel. Les liens partageables
`champinium://channel/<peerid>` (module `channel_link`) sont la forme
échangée entre utilisateurs (« copier le lien de mon channel ») ; `parse` est
tolérant et accepte aussi un `PeerId` nu. Se désabonner (`unsubscribe_channel`)
retire le suivi et la vue, **et** purge le stock proactif de seed constitué
pour cet émetteur (§6 bis) — sauf les manifestes épinglés, qui survivent au
désabonnement.

Nuance à connaître : la **liste** d'abonnements elle-même n'est jamais
publiée, mais le suivi actif émet un `fetch_feed` — donc un GET DHT — vers
`/champinium/feed/<peerid>` à chaque passe périodique. L'intérêt d'un nœud
pour un channel donné est donc **observable** par les pairs Kademlia situés
sur le chemin de cette requête. C'est inhérent au suivi actif voulu par la
spec (§2), pas un défaut d'implémentation — mais ça mérite d'être dit
explicitement plutôt que de laisser croire à une confidentialité totale.

### Aperçu de channel par lien : prévisualiser avant de s'abonner

Coller un lien `champinium://channel/<peerid>` (ou un PeerId nu) dans un des
trois fronts **ne s'abonne plus directement** — c'est une décision produit
délibérée : le collage ouvre d'abord une **fiche d'aperçu**
(`resolve_channel`), et c'est depuis cette fiche que l'utilisateur choisit
explicitement de s'abonner. Le champ de collage → bouton « Aperçu » (état de
chargement pendant l'appel réseau, potentiellement lent) → fiche affichant
nom/description/avatar + contenus connus, avec « S'abonner » / « Se
désabonner » selon l'état réel d'abonnement, ou « Channel bloqué » si
l'émetteur est bloqué localement (§7).

`Node::resolve_channel` résout **catalogue d'abord** (zéro appel réseau si
l'émetteur y figure déjà), sinon via la DHT (même vérification
signature/émetteur que `fetch_feed`), puis relit le catalogue qu'il vient
d'alimenter ; introuvable des deux côtés → `NotFound`.

Nuance de modération à connaître : un émetteur **bloqué localement reste
résolvable** — l'aperçu reste consultable (`blocked = true`) pour que
l'utilisateur puisse revoir ce qu'il a bloqué avant, par exemple, un
déblocage. Mais le checkpoint de modération à l'ingestion (lot d) continue de
**rejeter les feeds d'une clé bloquée avant `Catalog::apply`** : le feed d'un
émetteur bloqué **n'entre donc jamais au catalogue**, quel que soit le nombre
d'aperçus consultés. Pour honorer les deux à la fois, le chemin bloqué de
`resolve_channel` interroge la DHT lui-même et construit l'aperçu directement
depuis le `Feed` vérifié, sans jamais passer par `Catalog::apply` — l'aperçu
d'un channel bloqué est un instantané pur, il ne contourne pas le rejet à
l'ingestion.

**Partie B** (enregistrement du scheme `champinium://` auprès de l'OS —
`CFBundleURLTypes`/`onOpenURL` macOS, `x-scheme-handler` + instance unique
Linux, registre Windows — pour ouvrir un lien d'un clic depuis un navigateur,
plutôt que de le coller manuellement) est **différée à la Phase 6
(packaging)**, sur ce même `resolve_channel`.

### Lecture (`StorePolicy::Stream` par défaut)

```
clic « Lire » → open_stream(manifeste)
  get(manifeste) [modération #2] → playlist VOD complète servie sur
  http://127.0.0.1:<port>/<jeton>/index.m3u8 → lecteur natif
  requête de <n>.ts : cache local ? servi. sinon → tête de priorité de
  l'ordonnanceur, attente bornée (60 s → 503, le lecteur réessaie) ;
  préchargement 90 s devant la tête ; seek = nouvelle tête.
  Seed (channel souscrit) : segments au blockstore + annonce, complétion →
  réveil du seed proactif (SeedIndex sous quota).
  Stream : segments dans <blocs>/.streams/<id>/, purgés à close_stream.
  Moderated sur un segment → 403 + session figée (failed_reason).
```

Lecture progressive (ADR 0009) : le cœur sert la playlist et les segments sur
un serveur HTTP local (`127.0.0.1`, jeton d'URL 128 bits) plutôt que
d'attendre le téléchargement complet avant de rendre un fichier jouable — le
lecteur natif démarre en quelques secondes et le seek libre déclenche
simplement un déplacement de la tête de priorité. `fetch_hls` (téléchargement
complet en `index.m3u8` local) est retiré du FFI et reste au CLI comme export
hors ligne.

Depuis l'annonce par racine (ADR 0012), un segment n'est pas annoncé
fournisseur individuellement : `open_stream`/`get_with` passent le CID du
**manifeste** comme indice de racine, et chaque segment se récupère auprès
des fournisseurs de ce manifeste (repli sur les fournisseurs du CID du
segment lui-même si l'indice ne donne rien). Un segment mis en cache sous cet
indice reste **jamais annoncé** lui-même (seule la racine l'est) — cohérent
avec `StorePolicy::Seed` qui met en cache sans forcément annoncer chaque
bloc. CLI : `get <cid> --root <manifeste>` ; noyau : `Node::get_from(cid,
root)`.

`get` prend une politique de stockage explicite (`crate::p2p::StorePolicy`,
interne) : **`Stream`** (défaut de toute lecture/consommation — rend les
octets, ne cache pas, n'annonce pas) ou **`Seed`** (met en cache et s'annonce
fournisseur). **`seed-what-you-consume` est retiré** : un simple visionnage ne
fait plus du spectateur un fournisseur — testé par
`consumer_does_not_reseed_by_default`
([`crates/champinium-core/tests/replication.rs`](../crates/champinium-core/tests/replication.rs)).
`StorePolicy::Seed` reste utilisé en interne par la boucle de seed proactif
ci-dessous (§6 bis) — c'est elle, pas la lecture, qui décide quoi retenir.

### Seed proactif des abonnements : quota, éviction, pins (§6 bis)

Depuis le retrait de seed-what-you-consume, la persistance du contenu dépend
d'un mécanisme **explicite et borné** plutôt que d'un effet de bord de la
lecture : chaque nœud retient et resert proactivement les publications des
channels **auxquels il est abonné**.

- **`SeedIndex`** ([`crates/champinium-core/src/seeding.rs`](../crates/champinium-core/src/seeding.rs)) :
  logique pure (aucun accès réseau), persistée en JSON dans le dotfile
  **`.seed_index`** à côté des blocs (comme `.channel_profile`,
  `.subscriptions`). Indexe les publications retenues par émetteur, un
  ensemble de manifestes **épinglés** (`pin`/`unpin`, exemptés d'éviction) et
  un compteur d'octets total.
- **Quota** : un budget d'octets, persisté dans le dotfile **`.seed_quota`**
  (20 Gio par défaut, `DEFAULT_SEED_QUOTA_BYTES`), modifiable via
  `set_seed_quota(bytes)`.
- **Boucle de seed** (`seed_loop`/`seed_pass` dans
  [`p2p.rs`](../crates/champinium-core/src/p2p.rs)) : passe périodique en
  **round-robin** sur les émetteurs souscrits (l'index de départ tourne à
  chaque passe, pour ne pas toujours favoriser le même émetteur en tête de
  liste) ; réveillée aussi par changement de catalogue, de quota ou
  désabonnement (`subscribe_seed`/canal de réveil dédié, pas seulement le
  minuteur).
- **Éviction sous pression de quota, à deux étages** (`make_room_for`/
  `eviction_order`, [ADR 0014](adr/0014-long-tail-persistence.md)) : quand
  une nouvelle publication ne rentre plus sous quota, `eviction_order` trie
  d'abord par **étage** — les publications d'émetteurs **non souscrits**
  (retenues via seed de ce que je regarde, ci-dessous) partent **avant**
  celles d'émetteurs souscrits, quelle que soit leur réplication respective —
  puis, à l'intérieur de chaque étage, par **réplication décroissante** (ce
  qui est déjà bien répliqué ailleurs sur le réseau part en premier — mesurée
  via les providers DHT du manifeste, `get_providers`), puis par ancienneté
  croissante en cas d'égalité. Un abonnement est une intention explicite ;
  un visionnage, une opportunité — l'étage encode cette différence sans
  toucher au calcul de réplication existant. Les manifestes **épinglés** sont
  exclus des candidats à l'éviction, dans les deux étages.
- **Amortisseur anti-oscillation (dampener)** : l'éviction n'a lieu que si la
  réplication de la victime potentielle est **strictement supérieure** à
  celle du candidat entrant (`victim_replication > candidate_replication`,
  jamais `>=`) — sans cette inégalité stricte, deux nœuds à la limite de leur
  quota et à réplication égale s'évinceraient mutuellement en boucle
  (thrashing) au lieu de stabiliser leur seed. C'est un compromis assumé :
  sous cette condition, une publication un peu trop volumineuse peut rester
  bloquée hors quota plutôt que de forcer une éviction à réplication égale.
- **Pins** : `pin_content(manifest_cid)`/`unpin_content(manifest_cid)`
  épinglent/dé-épinglent un manifeste manuellement. **Tout contenu publié par
  le nœud lui-même est auto-épinglé à l'ingestion** (`ingest_file`) — un
  créateur ne voit jamais son propre contenu évincé par sa propre boucle de
  seed.
- **Seed de ce que je regarde, opt-in** (dotfile `.seed_watched`, défaut
  `false`, [ADR 0014](adr/0014-long-tail-persistence.md)) : activé, une
  lecture (`open_stream`) d'un manifeste **hors abonnement** dont l'émetteur
  est identifiable au catalogue prend `StorePolicy::Seed` au lieu de
  `Stream` ; à la **complétion** de la session, la publication entre au
  `SeedIndex` sous cet émetteur, **non épinglée**, sous le même quota que les
  abonnements (canal `seed_now` consommé par `seed_loop`, qui appelle
  `seed_publication` directement — pas le round-robin des abonnements). Sans
  émetteur identifiable au catalogue, ou l'option désactivée, la lecture
  reste `Stream` : rien n'est retenu. Une session fermée avant complétion
  purge les segments déjà récupérés (`remove_unshared_blocks`) plutôt que de
  laisser des orphelins hors quota ; pour un manifeste **souscrit**, le
  comportement est inchangé (le seed proactif complète plus tard). C'est
  l'étage **non souscrit** de l'éviction ci-dessus qui rend cette rétention
  sûre à activer : elle cède toujours la place aux abonnements sous pression
  de quota. `FfiCatalogEntry.seeded_count > 0` sur une entrée non souscrite
  s'affiche « conservé » côté fronts.
- **Désabonnement** (`unsubscribe_channel`) : purge du `SeedIndex` les
  publications **non épinglées** de l'émetteur retiré, **y compris les
  publications regardées** retenues via seed de ce que je regarde (elles ne
  sont jamais épinglées) ; les blocs devenus orphelins (non référencés par
  une autre publication encore indexée) sont supprimés du blockstore. Les
  manifestes épinglés de cet émetteur survivent au désabonnement.
- **Couplage avec les provider records DHT** : l'éviction retire la
  publication du `SeedIndex` et supprime ses blocs devenus orphelins, mais ne
  retire **pas** le provider record Kademlia annoncé pour ce CID (pas
  d'appel `stop_providing`/`unprovide`) — celui-ci s'éteint naturellement par
  expiration TTL côté DHT. La stabilité de l'amortisseur anti-oscillation
  ci-dessus **dépend de ce choix** : mesurer la réplication en incluant un
  provider record qu'on vient soi-même de retirer changerait le calcul
  d'éligibilité à la volée et réintroduirait le risque de thrashing que le
  dampener cherche à éviter. (Ce choix est **propre à l'éviction de quota** : la
  purge de **modération**, elle, appelle bien `stop_providing` pour cesser
  d'annoncer un contenu banni — voir §7.)
- **Annonce par racine (ADR 0012)** : le « provider record Kademlia » ci-dessus
  ne porte que sur le **manifeste** de la publication, pas sur chacun de ses
  segments — l'annonce par racine évite les centaines de records par heure de
  vidéo qu'une annonce par segment produirait. Les segments se récupèrent
  auprès des fournisseurs du manifeste (indice de racine transmis à
  `get_with`), avec repli sur les fournisseurs du CID du segment lui-même.
- **Réplication toutes-directions supprimée à dessein** : le lot (c) retire
  aussi `replicate_under_provided` et les flags de démon associés
  (`--replication-target`/`--replicate-max`) — un nœud ne réplique plus
  spontanément du contenu hors de ses abonnements. Ne pas réintroduire cette
  réplication opportuniste sans décision explicite de spec (règle §3 de la
  spec channels).

Consommer ne réplique plus automatiquement (§ ci-dessus) : la mitigation du
risque « un contenu sans seeder disparaît » (risque #1) repose désormais sur
le seed proactif des abonnés et les pins, pas sur la lecture.

### Persistance active

- **Maintenance intégrée au nœud** (`maintenance_loop`,
  [ADR 0014](adr/0014-long-tail-persistence.md)) : réannoncer les **racines**
  détenues (`reprovide_all` — le store de providers Kademlia étant volatil ;
  les segments indexés par le `SeedIndex` en sont exclus, annonce par racine,
  ADR 0012) et republier les feeds signés connus (`republish_known_feeds` —
  le sien, ceux des abonnements, les listes de modération tierces en cache)
  n'est plus le rôle du démon `champinium-seed` : c'est une boucle du
  **nœud** lui-même, démarrée au **premier `listen` réussi** (flag
  `maintenance_started`, une seule fois par nœud, quel que soit son
  porteur), puis une passe toutes les `REPROVIDE_INTERVAL` (1 h, injectable
  pour les tests). La **première passe réelle** n'a lieu que dès qu'un
  premier pair est connecté (bootstrap, mDNS ou connexion manuelle, courtes
  tentatives toutes les 2 s tant qu'aucun pair n'est joignable) : tous les
  porteurs réels appellent `listen` avant de joindre le réseau, donc une
  passe lancée immédiatement trouverait une table de routage vide et
  n'atteindrait personne — aucune passe ni aucun log de succès sans pair
  connecté. Avant ce déplacement, un nœud ouvert par un front (FFI ou GTK)
  sans démon installé ne réannonçait jamais rien après un redémarrage : ce
  qu'il seedait devenait introuvable jusqu'au TTL des records Kademlia.
  `Node::open`/`new` restent sans effet réseau implicite (pas d'appel à
  `listen`) — la construction d'un `Node` reste inerte pour les tests
  unitaires.
- **`champinium-seed`** (démon, fichiers de service dans
  [`infra/services/`](../infra/services)) est donc **simplifié** : il ouvre,
  écoute, bootstrap, puis attend `ctrl_c` — la maintenance périodique tourne
  déjà dans le nœud dès le `listen`. Sa seule raison d'être restante : **servir
  quand l'application est fermée**. L'app seede tant qu'elle est ouverte ; le
  démon, le reste du temps. Il **ne publie pas de feed** (la publication reste
  le rôle du nœud créateur) et **ne fait pas de réplication opportuniste**
  au-delà des abonnements (voir §6 bis, ci-dessus) : ce qu'il détient à
  seeder est entièrement décidé par la boucle de seed proactif du nœud, sur
  ses propres abonnements (et, opt-in, ce qu'il regarde — §6 bis).
- Un bloc local **corrompu** (crash pendant écriture) n'est pas fatal : `get`
  détecte l'incohérence d'intégrité et re-télécharge du réseau, ce qui répare
  le fichier.

### Stockage froid : filet de dernier recours opt-in (ADR 0008, lot CS-a)

Depuis le retrait de seed-what-you-consume, un contenu sans abonné disparaît
quand son créateur s'éteint (choix assumé). Le **stockage froid** offre à un
créateur qui tient à la pérennité de son contenu un filet **optionnel**, sans
imposer de coût à personne ni composant central. Tout vit **derrière la feature
cargo `cold-storage`**, absente des builds par défaut : aucune dépendance
supplémentaire n'entre dans le graphe par défaut.

**Périmètre livré (CS-a) : récupération/repli uniquement.** Sous la feature,
le seul ajout est `reqwest` (HTTP pur : GraphQL de découverte + GET) — **pas
de `rsa`**. `cargo deny` reste donc propre **sans aucun ignore ajouté**
(l'advisory RUSTSEC-2023-0071 Marvin ne peut pas s'appliquer : `rsa` n'est
tirée par aucune configuration). **L'archivage Arweave (signature, upload) est
différé d'implémentation** : la seule voie de signature RSA-PSS passait par la
crate `rsa`, dont toute version disponible est vulnérable (0.9 stable sans
mitigation, 0.10 encore en pré-release). La décision de conception (ADR 0008)
tient ; seule son implémentation attend une voie sans CVE (`rsa` 0.10.0 stable,
ou une crate Arweave maintenue).

- **Trait `ColdStore`** (`retrieve` uniquement) — isole le backend ; Filecoin
  pourra s'ajouter sans toucher au repli. Seul backend aujourd'hui :
  `ArweaveColdStore` (module
  [`coldstore/`](../crates/champinium-core/src/coldstore)).
- **Récupération = repli, jamais chemin principal.** Le seul point d'entrée est
  `Node::get_with`, **uniquement quand le P2P conclut à `NoProviders`**. Tout
  octet récupéré est **vérifié contre son CID** avant tout usage (une gateway
  peut servir du silence, jamais du faux). Ensuite le flux normal reprend : la
  politique `Seed`/`Stream` est inchangée (souscrit → le contenu ré-entre au
  SeedIndex et **réamorce le réseau P2P** ; sinon lecture sans trace), et le
  **checkpoint de modération #2 est inchangé** — l'archive ne contourne aucune
  modération. Le repli est **débrayable** (dotfile `.cold_enabled`, actif par
  défaut) : interroger une gateway par CID révèle à cette gateway l'intérêt de
  l'IP pour ce CID — surface d'observation différente du P2P pur, documentée avec
  la même franchise que l'observabilité DHT du suivi actif (§6).
- **Archivage : différé d'implémentation.** La conception (archivage en deux
  temps créateur-paie — devis puis confirmation — et forme par item-tx : une
  transaction Arweave par item, imposée par la récupération par CID) reste
  actée par l'ADR 0008, mais **n'est pas implémentée** : elle exige une
  signature RSA-PSS sans dépendance CVE, indisponible aujourd'hui. Aucune API
  d'archivage (`archive_publication`/`confirm_archive`), aucun type de reçu,
  aucun portefeuille n'est présent dans le code livré. À reprendre dès qu'une
  voie sans CVE existe.
- **Couverture par mocks, sans réseau.** Le repli (récupération, vérification
  CID, repli sous `NoProviders`, débrayage, modération #2) est testé contre des
  gateways `wiremock` — aucun accès réseau réel. Le job CI `cold-storage`
  build+clippy+teste la feature (§10).
- **CLI** (gatée par la feature `cold-storage` du CLI) : `cold-retrieval`
  (réglage du repli) uniquement. Les commandes d'archivage sont différées avec
  l'archivage. Les fronts ×3 (contrat FFI v10) restent **hors périmètre CS-a**
  (lot CS-b).

## 7. Modération : le garde-fou obligatoire

La suppression centrale est impossible par construction → la modération est
**côté nœud, active par défaut, non désactivable**, en trois checkpoints qui
passent tous par le même moteur :

1. **Ingestion** (`add`) : un CID matché n'est ni stocké ni annoncé.
2. **Réception** (`get`) : ni récupéré, ni mis en cache, ni reseedé — et le
   refus émet un **rapport signé** sur `champinium/reports/v1` (best-effort).
3. **Service** (requête entrante de bloc) : jamais servi.

Source de blocage : les denylists **signées, distribuées par le réseau**
(modèle fédéré : chaque nœud choisit qui suivre ; signature vérifiée) —
décision figée par l'[ADR 0011](adr/0011-reputational-moderation.md), qui
remplace partiellement l'[ADR 0002](adr/0002-node-side-moderation.md). Le
binaire n'embarque **aucune liste** : `Moderation::new()` démarre vide, seule
une **ancre de confiance compilée** (`deny/project.issuer`, le PeerId de
l'éditeur de la liste projet) est inaltérable à l'exécution. La liste
elle-même est un record DHT récupéré et mis à jour **sans nouvelle release**.

### Ancre de confiance et distribution réseau (denylist v3, ADR 0011)

Un CID Champinium ne matchera jamais une base de hash externe : chaque CID
est un segment HLS issu du réencodage local, quand les bases connues sont
perceptuelles — le hash exact ne protège que contre un contenu précis déjà
vu sur le réseau. D'où le choix **réputationnel primaire** : bannir un
émetteur (`key_entries`) plutôt que d'accumuler des CIDs.

- **Ancre** : `deny/project.issuer` (PeerId compilé via `include_str!`,
  [`moderation::PROJECT_ISSUER`]) ne peut pas être retiré par l'API
  (`unsubscribe_denylist_issuer` → `InvalidInput`) ; un binaire recompilé
  sans cette clé le peut, comme toujours.
- **Distribution** : `champinium-denylist/v3` (v2/v1 rejetés, zéro-compat) —
  `seq` u64 **signé** en plus de `entries`/`key_entries`, LWW par éditeur (une
  liste avec `seq` ≤ au `seq` connu de cet éditeur est ignorée). Publiée dans
  la DHT sous `/champinium/denylist/<peerid-éditeur>`
  (`Node::publish_denylist`), filtrée à l'entrée (taille ≤ `MAX_DENYLIST_SIZE`
  = 1 Mio, signature, émetteur = clé). Bornes : `entries` + `key_entries`
  cumulés ≤ `MAX_DENYLIST_ENTRIES` = 65 536.
- **DHT record size**: `MAX_KAD_PACKET_SIZE` (4 MiB + 64 KiB) lets the DHT carry any feed that
  gossip accepts and any list within the bounds above. `MAX_DHT_STORE_BYTES` (about 1.6 GB) bounds
  the total stored in memory for other peers.
- **Souscription par éditeur** (`subscribe_denylist_issuer`, persistance
  `.denylist_issuers`) : fetch immédiat, suivi **périodique**
  (`FOLLOW_INTERVAL`, même boucle que les abonnements de channel), rattrapage
  au **démarrage**. **Cache hors ligne** : chaque liste récupérée est mise en
  cache (`.denylists/<peerid>.json`), rechargé **avant tout réseau** à
  l'ouverture du nœud.
- **Startup purge**: cached lists applied at startup purge like a list that has just arrived,
  before the node listens.
- **Republication** : `Node::republish_known_feeds`, appelée par la boucle de
  maintenance du nœud (`maintenance_loop`, §6 « Persistance active »,
  [ADR 0014](adr/0014-long-tail-persistence.md)) republie aussi les listes
  tierces en cache — une liste dont l'éditeur est hors ligne ne s'éteint pas
  au TTL du `MemoryStore` Kademlia tant qu'un abonné tourne (front, CLI ou
  démon `champinium-seed`).
- L'éditeur projet est **toujours réinséré** dans les éditeurs suivis et non
  retirable. Une liste d'un éditeur **non souscrit** récupérée par ailleurs
  n'est **jamais appliquée**.
- **Moteur indexé par éditeur** : retirer un éditeur retire ses entrées
  seules ; une entrée portée par deux éditeurs reste bloquée tant qu'un seul
  des deux la maintient.
- **Conséquence assumée** : un nœud neuf n'est protégé qu'après la première
  récupération de la liste projet (ou jamais si aucune liste n'est publiée
  sous cette clé) — état visible dans les fronts (« jamais récupérée »). La
  clé privée projet est un secret opérationnel hors dépôt ; sa rotation exige
  une release (nouvelle valeur compilée). Contrat FFI **v13** ; voir
  [`deny/README.md`](../deny/README.md) pour la procédure de publication.

### Modération par clé (denylist v3)

Une denylist v3 ([`moderation`](../crates/champinium-core/src/moderation.rs))
peut bannir des **émetteurs entiers** (`key_entries`, PeerIds) en plus de CIDs
isolés (`entries`). Une clé bannie voit **tout** son contenu refusé, quel que
soit son CID, aux mêmes checkpoints — c'est la réponse au créateur récidiviste
qui republie sous de nouveaux CIDs. Bannir une clé est un acte **fédéré et
assumé** : un éditeur de denylist désigne nommément une identité (vérifiée par
sa clé) et signe ce choix ; ses abonnés en héritent explicitement.

**Absence délibérée d'un ensemble de CIDs bloqués dérivé des feeds.** Bannir
une clé bloque le contenu **attribué localement** à cette clé (via le catalogue
reconstruit et l'index de seed), pas une liste de CIDs *extraite des feeds* de
cette clé. La distinction est le cœur du design anti-censure : un feed ne
**prouve pas la propriété** d'un CID — n'importe qui peut lister le CID d'un
tiers dans son propre feed. Si bannir une clé purgeait tous les CIDs qu'elle
*mentionne*, un émetteur banni (ou un attaquant qui se fait bannir exprès)
pourrait faire **censurer le contenu légitime d'un tiers** en le listant dans
son feed avant le ban — une censure par injection. L'enforcement par clé se
limite donc strictement à ce que **ce nœud** a lui-même attribué à l'émetteur ;
aucun blocage n'est propagé vers des CIDs sur la seule foi d'un feed. C'est un
invariant à préserver : ne jamais dériver un blocklist de CIDs à partir du
contenu des feeds.

Enforcement d'une clé bannie, aux mêmes points que par CID :
- **catalogue** : un feed d'un émetteur banni est rejeté à l'ingestion
  (`fetch_feed_inner`/`handle_feed_message`), jamais appliqué ;
- **purge rétroactive à la souscription** : souscrire une denylist v3 purge
  immédiatement toute entrée de catalogue **déjà présente** dont l'émetteur est
  désormais banni (pas seulement les clés de *cette* liste — une clé a pu être
  bannie avant que son feed n'arrive) ;
- **attribution after a restart**: the catalogue is rebuilt from the network and starts empty, so
  the purge also visits the issuers of the persisted seed index. A block known to neither is
  attributed to nobody and stays until its CID is listed;
- **abonnement refusé** : `subscribe_channel` sur une clé bannie échoue en
  `Moderated` (refus délibéré, pas erreur de saisie) — sinon un abonné
  exempterait l'émetteur de la borne du catalogue tout en le rejetant par
  ailleurs, et ferait tourner le suivi actif en pure perte.

### Blocage local de channel (strictement privé)

Distinct de la denylist fédérée : un utilisateur peut **bloquer localement** un
channel (`block_channel`, dotfile privé `.blocked_channels` à côté des blocs).
C'est une préférence **strictement locale et privée** — **aucun effet réseau** :
pas de rapport, pas de record signé, rien de publié (à l'inverse d'un ban de
denylist, qui est un choix fédéré partagé). Le channel disparaît des deux vues
(Abonnements et Explorer), n'est plus jamais retéléchargé, et l'abonnement
éventuel est retiré. La **purge locale outrepasse les pins** : contrairement à
l'éviction de quota (lot c), la modération locale supprime aussi les manifestes
épinglés de cet émetteur — un utilisateur qui bloque veut tout effacer, pins
compris. `unblock_channel` retire seulement la préférence ; rien n'est
retéléchargé automatiquement, le contenu revient naturellement au prochain feed
reçu de cet émetteur. `blocked_channels()` liste les PeerIds bloqués (le nom
n'est plus au catalogue après purge, d'où l'affichage par PeerId dans les
fronts).

### Purge rétroactive étendue (SeedIndex + `stop_providing`)

La purge de modération par émetteur (`purge_blocked_issuer`, partagée entre le
ban de denylist par clé et le blocage local) va au-delà du catalogue :

- retire l'entrée du **catalogue** local ;
- purge du **`SeedIndex`** les publications attribuées à l'émetteur (blocage
  local : **pins compris** ; ban denylist : idem via le même chemin) et
  **supprime les blocs devenus orphelins** du blockstore (un bloc encore
  référencé par la publication d'un autre émetteur non bloqué est préservé) ;
- **arrête d'annoncer ce nœud comme fournisseur** de chaque CID purgé
  (`stop_providing`). `libp2p-kad` 0.48 (via libp2p 0.56) expose
  `Behaviour::stop_providing`, qui retire **immédiatement le provider record
  local** — pas de repli sur la seule expiration TTL. Limite assumée : les
  copies du provider record déjà propagées chez des pairs distants ne sont pas
  rappelées et s'éteignent à leur propre TTL (best-effort, comme `provide`).
  `stop_providing` n'émet aucun rapport ni signal aux pairs — cohérent avec le
  caractère strictement local du blocage.

> Nuance vs l'éviction de quota (§6 bis) : l'éviction, elle, **n'appelle pas**
> `stop_providing` (elle retire du SeedIndex et supprime les orphelins, mais
> laisse le provider record expirer par TTL) — c'est voulu, la stabilité de
> l'amortisseur anti-oscillation en dépend. La purge de **modération** est le
> seul chemin qui retire activement le provider record local, parce qu'un
> contenu banni ne doit pas continuer à être annoncé.

Autour, trois mécanismes d'écosystème :

- **Signalement par CID, pondéré par les clés de confiance** ([ADR 0015](adr/0015-trusted-reports.md)) :
  les pairs agrègent les rapports par CID (rapporteurs **distincts**, agrégat
  borné), **séparés en deux étages** — les rapporteurs **de confiance** (dont
  le PeerId figure parmi les éditeurs de denylist souscrits, ADR 0011) d'un
  côté, tous les **autres** de l'autre (`ReportTally { trusted, others }`).
  Les identités Ed25519 étant gratuites, un compteur unique serait
  trivialement gonflable par sybil ; l'étage de confiance a sa propre borne
  de CIDs suivis (pas de plafond par CID — l'ensemble de confiance est petit
  et choisi par l'utilisateur) et, **chez le nœud qui a souscrit le
  rapporteur**, n'est jamais affamé par l'étage « autres » ni l'inverse. La
  garantie s'arrête là : sur un pair tiers qui ne suit pas le même éditeur, ce
  rapport tombe à l'étage « autres » et, cet étage saturé, n'est ni agrégé ni
  relayé (`Ignore`) — l'étage de confiance protège la **lecture locale**, pas
  la **propagation** (voir les limites de l'ADR 0015).
  `subscribe_denylist_issuer`/`unsubscribe_denylist_issuer`
  reclassent à chaud (`retrust`) les rapporteurs déjà connus entre étages —
  un éditeur souscrit devenu hostile reste compté « de confiance » tant
  qu'il reste souscrit, s'en désabonner le reclasse immédiatement. Le livre
  reste **local, subjectif et non persisté** (chaque nœud a son propre
  ensemble de confiance, reconstruit par gossip après chaque redémarrage).
  **Aucun effet automatique** sur le contenu, **aucune exposition FFI ni
  affichage dans les fronts par conception** — c'est un outil réservé aux
  éditeurs de denylist. CLI `reports [--all]` : par défaut, seuls les CIDs
  avec au moins un rapporteur de confiance sont listés (un compteur
  « autres » seul n'apparaît pas sans `--all`), triés par `trusted`
  décroissant puis `others`.
- **Signalement par channel** (`report_counts_by_channel`, lot d) : jointure
  **locale, lecture seule** entre l'agrégat de rapports par CID et le mapping
  CID→émetteur du catalogue reconstruit — pour chaque émetteur, `(ReportTally
  cumulé, nombre de CIDs distincts signalés qui lui sont attribués)`. Aide un
  éditeur de denylist à repérer un émetteur globalement problématique
  (candidat à un `key_entries`), la colonne `trusted` du cumul étant la seule
  résistante aux clés jetables. **Aucun effet automatique**, et deux limites
  assumées : un CID signalé absent du catalogue local (émetteur jamais vu)
  n'est pas attribué, et un **CID revendiqué par plusieurs émetteurs n'est
  attribué à aucun** — lister un CID dans son feed ne prouve pas qu'on en est
  le publieur (invariant anti-censure du lot d), désigner un gagnant
  permettrait à un publieur hostile de voler les signalements d'un tiers et de
  blanchir son propre channel. Dans les deux cas le CID reste compté au seul
  agrégat global par CID. CLI : `reports --by-channel [--all]` — `--all` est
  aussi le seul moyen de voir les signalements émis par ce nœud lui-même (sa
  clé n'est pas un éditeur souscrit, ses refus tombent en « autres »).
- **Peer scoring gossipsub** : émettre des feeds/rapports invalides dégrade le
  score du pair → ses messages ne sont plus relayés → graylist. Avec le
  catalogue borné à 1024 émetteurs (refus-quand-plein, pas d'éviction), c'est
  la défense contre l'inondation par clés jetables.

## 8. La frontière FFI : le contrat v15

La surface UniFFI de [`ffi.rs`](../crates/champinium-core/src/ffi.rs) est
**le contrat** entre le noyau et les fronts (tableau exhaustif dans [`ffi-contract.md`](ffi-contract.md), protocole de
changement dans [`AGENTS.md`](../AGENTS.md)). Ce qui la caractérise :

- **Async de bout en bout** : les méthodes réseau sont des `async fn` tokio
  exposées telles quelles à Swift (`await`) et C# (`Task`) — le risque
  technique n°1 du projet, éprouvé depuis la Phase 0.
- **Événements par callback** : `CatalogListener.on_catalog_updated()` est
  rappelé (hors thread UI) à chaque changement du catalogue ; le front
  re-dispatche vers son thread principal et relit l'instantané `catalog()`.
  Choix assumé vs un `Stream` : tic fusionnable + relecture d'instantané, plus
  simple des deux côtés.
- **Aperçu de channel par lien (v9)** : `resolve_channel(lien-ou-peerid) ->
  FfiChannelPreview` (async), même tolérance de parsing que
  `subscribe_channel`/`block_channel` (lien `champinium://channel/<peerid>` ou
  PeerId nu). Record `FfiChannelPreview { peer_id, name, description,
  avatar_cid, items, subscribed, blocked }` — identité éditoriale aplatie,
  même choix que `FfiCatalogEntry`. `subscribe_channel`/`unsubscribe_channel`
  ne changent pas (toujours contrat v6) : l'aperçu et l'abonnement restent
  deux actions FFI distinctes, voir §6.
- **Débrayage du repli de récupération froide (v10)** : `cold_retrieval_enabled()
  -> bool` (sync) et `set_cold_retrieval(enabled)` (sync, persiste dans
  `.cold_enabled`) — surface identique que le binaire soit compilé avec la
  feature cargo `cold-storage` ou non ; seul l'effet réseau réel dépend de la
  feature (§6, ADR 0008).
- **Lecture progressive (v11, ADR 0009)** : `open_stream(manifest_cid) ->
  FfiStreamSession { id, url, total_segments }` (async — récupère le
  manifeste, `Moderated`/`NotFound` sortent ici ; `url` = playlist HLS VOD
  servie sur `127.0.0.1`, à passer telle quelle au lecteur natif, seek libre),
  `close_stream(id)` (async, idempotent), `stream_status(id) ->
  FfiStreamStatus { fetched_segments, total_segments, failed_reason }` (sync).
  Callback interface **`StreamListener`** (`on_stream_updated(id)`), même
  patron que `CatalogListener`/`SeedListener`. `fetch_hls` est **retiré du
  FFI** (rupture) — le téléchargement complet reste au CLI comme export hors
  ligne. Politique de stockage inchangée : `Seed` si channel souscrit
  (complétion → réveil du seed proactif), `Stream` sinon.
- **Erreurs typées** : `FfiError::{Moderated, Network, NotFound, InvalidInput,
  Internal}` — un contenu bloqué par la modération s'affiche « contenu
  bloqué », pas comme une panne réseau.
- **Provenance déclarée (v12, ADR 0010)** : `FfiProvenanceMode { Generated,
  Assisted, Captured, Undeclared }` et record `FfiProvenance { mode, tools }` ;
  `FfiContentItem` et `FfiSearchHit` gagnent `provenance` (rupture pour qui
  construit le record — `FfiCatalogEntry.items` et `FfiChannelPreview.items`
  en héritent). **Retrait** de `publish_feed(cids)` : une entrée sans
  déclaration n'est plus valide, `publish_feed_with(items)` reste l'unique
  chemin de publication. `search`/`search_tag` matchent aussi les outils
  déclarés ; les outils sont annoncés dans la DHT sous le même préfixe que les
  tags. Une déclaration est une affirmation signée du publieur, pas une
  preuve ; aucune UI de saisie côté fronts — la publication reste CLI-only
  (`ingest --provenance <mode> --tool …`, provenance obligatoire).
- **Bindings générés au build, jamais commités** : Swift via
  UniFFI/XCFramework (`just macos-prepare`), C# via `uniffi-bindgen-cs`
  (`just gen-csharp`). Le front Linux consomme le crate **directement** (pas
  de FFI). `CONTRACT_VERSION` (=15) permet aux fronts de détecter une
  incompatibilité au démarrage.
- **Listes de modération distribuées (v13, ADR 0011)** : **retrait** de la
  souscription par fichier JSON — une liste ne se souscrit plus par fichier
  mais par **éditeur** (clé), récupérée dans la DHT et suivie. Record
  `FfiDenylistSource { peer_id, name, seq, entry_count, key_count, updated,
  locked, fetched }` ; `denylist_sources()` (sync — l'éditeur projet,
  verrouillé, toujours présent), `subscribe_denylist_issuer(link_or_peer_id)`
  (async — lien `champinium://denylist/<peerid>` ou PeerId nu),
  `unsubscribe_denylist_issuer(peer_id)` (async — `InvalidInput` sur l'éditeur
  projet), `denylist_link(peer_id)` (sync). Callback interface
  **`ModerationListener`** (`on_moderation_updated()`), même patron que
  `CatalogListener`/`SeedListener`/`StreamListener`. Les trois fronts affichent
  un volet « Listes de modération » (liste projet verrouillée avec cadenas,
  « Retirer » pour les autres, champ de collage + « Suivre », état « jamais
  récupérée » tant que rien n'est en cache) ; un lien
  `champinium://denylist/<peerid>` ouvre le volet prérempli **sans souscrire**.
- **Découverte initiale (v14, ADR 0013)** : `bootstrap() -> u32` (async —
  compose vers la liste effective compilée ∪ persistée puis
  `kademlia.bootstrap()`, renvoie le nombre de bootstraps dont le dial a été
  **accepté**, la connexion n'étant pas garantie), `connected_peers() -> u32`
  (async), `add_bootstrap(multiaddr)` (async — `InvalidInput` sans `/p2p/` ou
  au-delà de 64 entrées sur l'union dédupliquée), `bootstraps() ->
  Vec<String>` (sync), `mdns_enabled() -> bool` / `set_mdns(enabled)` (sync,
  persiste dans `.mdns_enabled`, effet au prochain démarrage ; actif par
  défaut pour `Node::open` — fronts, CLI — seulement). Les trois fronts
  appellent `bootstrap()` après `listen`, affichent « réseau : N pair(s) » et
  exposent l'interrupteur mDNS dans les réglages de seed.
- **Persistance de la longue traîne (v15, ADR 0014)** : `seed_watched() ->
  bool` / `set_seed_watched(enabled)` (sync, persiste dans `.seed_watched`,
  défaut `false`, effet **immédiat** contrairement à `set_mdns`) — active,
  une lecture hors abonnement dont l'émetteur est identifiable au catalogue
  passe en `StorePolicy::Seed` et entre au `SeedIndex` à la complétion, sous
  le même quota que les abonnements mais évincée en premier (éviction à deux
  étages, §6 bis). Les trois fronts affichent une case « Conserver et
  resservir ce que je regarde » dans le volet réglages de seed (même patron
  que la case mDNS : pas d'écriture au chargement) et un badge « conservé »
  sur une entrée non souscrite dont `seeded_count > 0`. CLI : `seed-watched
  [--set on|off]`.
- **Abonnements (v6)** : `subscribe_channel`/`unsubscribe_channel` (lien
  `champinium://channel/<peerid>` ou PeerId nu), `subscriptions` (liste
  locale), `catalog_subscribed` (catalogue restreint aux émetteurs souscrits)
  et `channel_link` (lien partageable du channel de ce nœud). Aucune de ces
  méthodes ne touche au réseau de façon synchrone-bloquante côté front : le
  suivi actif tourne dans la boucle de fond du noyau (§6).
- **Seed proactif — quota, stats, pins (v7)** : `seed_quota()`/
  `set_seed_quota(bytes)`, `storage_stats() -> FfiStorageStats {used_bytes,
  quota_bytes}`, `pin_content(manifest_cid)`/`unpin_content(manifest_cid)`
  (CID invalide → `InvalidInput`). `FfiCatalogEntry` gagne `seeded_count`,
  `total_count` (couverture du seed proactif sur le feed courant de
  l'émetteur) et `pinned` (manifestes épinglés de ce feed) — rupture pour qui
  construit le record, d'où le bump de contrat. Callback interface
  **`SeedListener`** (`on_seed_updated()`), même patron que
  `CatalogListener` : notifie toute publication nouvellement seedée, éviction
  ou purge au désabonnement ; le front re-dispatche puis relit
  `storage_stats()`/`catalog()`.
- **Blocage local de channel (v8)** : `block_channel(lien-ou-peerid)` (async :
  persiste puis purge catalogue + SeedIndex + blocs + `stop_providing`, §7),
  `unblock_channel(peer_id)`, `blocked_channels() -> Vec<String>` (liste locale
  des PeerIds bloqués). Un lien `champinium://channel/…` ou un PeerId nu sont
  acceptés ; une entrée illisible → `InvalidInput`, une clé déjà bannie par
  denylist ou une opération de modération → `Moderated`. Le blocage est
  **strictement local** : aucune de ces méthodes n'émet quoi que ce soit sur le
  réseau. Côté fronts, l'action « Bloquer » vit dans la vue **Explorer** (on ne
  bloque pas un abonné sans se désabonner) et les channels bloqués se gèrent
  depuis un volet dédié **« Channels bloqués »** (déblocage par PeerId).

Les trois fronts ([`apps/macos`](../apps/macos),
[`apps/windows`](../apps/windows), [`apps/linux`](../apps/linux)) font tous la
même chose et rien d'autre : ouvrir le nœud (répertoire durable par OS),
écouter, se connecter, afficher le catalogue (réactif), chercher, lire avec le
lecteur natif (AVPlayer / MediaPlayerElement / GStreamer), nettoyer leurs
répertoires de lecture temporaires. Chacun offre deux vues : **Abonnements**
(par défaut, restreinte à `catalog_subscribed`) et **Explorer** (catalogue
complet, opt-in derrière un avertissement — un nœud non souscrit peut exposer
du contenu que l'utilisateur n'a pas choisi de suivre), avec désabonnement
possible depuis les deux vues. Coller un lien `champinium://channel/…` reste
une action manuelle dans l'app : l'enregistrement du scheme auprès de l'OS
(Info.plist / appxmanifest Protocol / .desktop, pour un clic direct depuis un
navigateur) est différé au packaging (Phase 6).

## 9. Cycle de vie local d'un nœud

```
<data-dir>/                    (paths::default_data_dir(), durable par OS)
├── node.key                   identité Ed25519 (0600) → PeerId stable
└── blocks/
    ├── <cid>                  un fichier par bloc (écrit atomiquement)
    ├── .own_feed.json         last feed signed by this node
    └── .feed_seq              dernier seq de feed publié (LWW au redémarrage)
```

Le catalogue, les scores gossip, les providers DHT et l'agrégat de rapports
sont **volatils** (reconstruits par écoute / réannonce). C'est voulu : l'état
qui compte vit dans le réseau, chaque nœud n'en garde qu'une vue.

**Exception: the node's own feed.** No other node is bound to keep it, and it is the only record
of what the creator declared (provenance, titles, tags).

- `publish_feed_with` signs the feed, saves it atomically, then sends it. If the save fails, the
  publication is refused.
- The feed carries its own `seq` and is written before `.feed_seq`. After a crash between the two
  writes, the highest `seq` wins, so no `seq` is lost or signed twice. A saved feed older than
  `.feed_seq` is not the last one and is ignored.
- At startup it goes back into the catalogue only if its signature is valid and its issuer is this
  node. This happens before the startup purge (§7), so a ban or a local block of this node's own
  key applies to it. An unusable file never prevents the node from starting.
- `Node::own_feed` tells "never published" from "published, but the last feed is not known here"
  (`OwnFeedUnknown`), which is the case of a data directory created before the feed was saved. The
  CLI then looks for the feed on the network. If it is not found, `add` and `ingest` refuse to
  publish (`--allow-unknown-feed` overrides this) and `serve` serves the blocks without
  publishing a feed. `fetch-feed --issuer <own PeerId> --peer <multiaddr>` recovers and saves it.

## 10. Build, CI, releases

- **Build** : `just` orchestre ([`justfile`](../justfile)) — `check`
  (fmt+clippy strict+tests), `gen-swift`/`gen-csharp`, `macos-build`,
  `macos-app`.
- **CI** ([`ci.yml`](../.github/workflows/ci.yml)) : commits conventionnels,
  fmt, `cargo-deny`, tests sur les 3 OS, + trois jobs de fronts (`linux-gui`,
  `macos-app`, `windows-app`) — les fronts non compilables en local sont validés
  là. Job `cold-storage` : build+clippy+test de la feature opt-in
  `cold-storage` (cœur **et** CLI), **sans** variable réseau — l'IT Arweave réel
  reste `#[ignore]`+env-gaté et n'y tourne jamais (§6, ADR 0008).
- **Releases** : release-please (pré-1.0 : un breaking change bumpe la
  **mineure**) ; à chaque release publiée, le workflow
  [`release-artifacts.yml`](../.github/workflows/release-artifacts.yml)
  attache les binaires (apps 3 OS + outils), **sans coût de signature**
  (palier gratuit — voir [`packaging.md`](packaging.md)).
- **Gouvernance** : `.intendant.toml` (subprojects rust + swift), audit 100.

## 11. Limites connues et où en sont les décisions

| Sujet | État | Référence |
|---|---|---|
| bitswap | différé (amont cassé ; le fetch multi-fournisseurs couvre le bénéfice pratique) — débloquable par un bump `multihash-codetable` côté beetswap | ADR 0006 |
| IPNS | différé, adossé à bitswap (sa valeur = interop IPFS public) ; durabilité déjà couverte par le seed proactif des abonnés + les pins | ADR 0007 |
| Recherche | locale (ce que le nœud a vu) + tags DHT ; pas d'index global — assumé | risque #4, §6 |
| Persistance | seed proactif des abonnés (quota + éviction à deux étages par réplication) + pins + seed opt-in de ce que je regarde ([ADR 0014](adr/0014-long-tail-persistence.md)) + maintenance intégrée au nœud (réannonce/republication dès `listen`) ; cold storage Arweave opt-in **livré** cœur+CLI+fronts (CS-a/CS-b, feature `cold-storage`) — repli de dernier recours CID-vérifié ([ADR 0008](adr/0008-cold-storage-arweave.md)) | risque #1, §6, §6 bis |
| NAT | relay v2 + DCUtR testés ; relays multipliables | risque #6 |
| Signature payante | palier gratuit livré ; notarisation/Authenticode différés | `packaging.md` |
| Windows/C# | validé par CI ; pas de stack intendant | `.intendant.toml` |
| Channels lot (c) | seed proactif des channels souscrits + quota + éviction + pins + retrait de seed-what-you-consume — **implémenté** (contrat FFI v7) | §6 bis |
| Channels lot (d) | denylist par clé (v2), blocage local privé de channel, purge rétroactive étendue (SeedIndex + `stop_providing`), signalements par channel — **implémenté** (contrat FFI v8) ; clôt la refonte channels (lots a–d) | §7 |
| Lecture progressive | serveur HLS local (`open_stream`/`close_stream`/`stream_status`), `fetch_hls` retiré du FFI (reste au CLI, export hors ligne) — **implémenté** (contrat FFI v11) | §6, [ADR 0009](adr/0009-progressive-hls-local-server.md) |
| Provenance déclarée | déclaration obligatoire et signée par entrée (mode + outils), feed v4, `publish_feed` sans métadonnées retiré du FFI — **implémenté** (contrat FFI v12) | §5, §8, [ADR 0010](adr/0010-declared-provenance.md) |
| Modération réputationnelle | ancre de confiance compilée (`deny/project.issuer`) + denylist v3 distribuée par le réseau (`seq` signé, LWW, cache hors ligne, suivi périodique), souscription par fichier JSON retirée du FFI — **implémenté** (contrat FFI v13) | §7, [ADR 0011](adr/0011-reputational-moderation.md) |
| Hygiène DHT | DHT Champinium **séparée** de la DHT IPFS publique (protocole dédié `/champinium/kad/1.0.0`) ; annonce par **racine** seule (manifestes, blocs nus, CIDs de feed/tag) — un segment sans indice de racine n'est plus découvrable seul (`get --root`) — **implémenté**, contrat FFI inchangé | §4, §6, [ADR 0012](adr/0012-dedicated-dht-and-root-providing.md) |
| Découverte initiale | bootstraps compilés (liste vide tant qu'aucun n'est publié) ∪ persistés, `Node::bootstrap()` appelé par les fronts/démons après `listen` ; mDNS débrayable ; transport DNS (`/dns4/`, `/dns6/`, `/dnsaddr/`) — **implémenté** (contrat FFI v14) | §2, §4, [ADR 0013](adr/0013-bootstrap-discovery.md) |
| Persistance de la longue traîne | maintenance (réannonce + republication) intégrée au nœud, démarrée au premier `listen` (le démon `champinium-seed` sert seulement app fermée) ; seed de ce que je regarde opt-in (`.seed_watched`, hors abonnement) ; éviction à deux étages (non souscrit avant souscrit) ; pas de réplication toutes-directions — **implémenté** (contrat FFI v15) | risque #1, §6, §6 bis, [ADR 0014](adr/0014-long-tail-persistence.md) |
| Signalements pondérés | `ReportBook` à deux étages (rapporteurs de confiance = éditeurs de denylist souscrits, bornes séparées, pas de plafond par CID côté confiance), reclassement à chaud à l'(dés)abonnement d'un éditeur, livre non persisté, aucune exposition FFI/fronts par conception — **implémenté** (contrat FFI inchangé, v15) | §7, [ADR 0015](adr/0015-trusted-reports.md) |

## 12. Carte des documents

- [`AGENTS.md`](../AGENTS.md) — principes, garde-fous, règles d'équipe et protocole de contrat.
- [`status.md`](status.md) — état d'avancement (source de vérité).
- [`ffi-contract.md`](ffi-contract.md) — contrat FFI (tableau v15).
- [`docs/adr/`](adr/) — décisions : libp2p vs iroh (0001), modération côté
  nœud (0002, partiellement remplacé par 0011), feeds signés (0003), transport
  de blocs (0006), IPNS (0007), stockage froid Arweave (0008), lecture
  progressive par serveur HLS local (0009), provenance déclarée (0010),
  modération réputationnelle (0011), DHT dédiée et annonce par racine (0012),
  découverte initiale (0013), persistance de la longue traîne (0014),
  signalements pondérés par les clés de confiance (0015)…
- [`docs/mvp-demo.md`](mvp-demo.md) / [`docs/gui-demo.md`](gui-demo.md) —
  démos de bout en bout (CLI validée ; GUI deux machines à dérouler).
- [`docs/deploy-bootstrap-relay.md`](deploy-bootstrap-relay.md) — opérer
  l'infra stateless.
- [`docs/packaging.md`](packaging.md) — distribution sans frais de signature.
