# docs/

Documentation Champinium. À étoffer à mesure des phases.

- Architecture de référence et phasing : [`architecture.md`](architecture.md),
  [`../AGENTS.md`](../AGENTS.md) et [`status.md`](status.md) (le spec de design
  initial est un artefact local hors repo).
- Contrat FFI (surface UniFFI, tableau exhaustif) : [`ffi-contract.md`](ffi-contract.md).

À documenter au fil de l'eau :
- Procédure pour faire tourner son propre bootstrap / relay (Phase 1/4).
- Format de denylist signée et souscription multi-listes (Phase 2/5).
- Limites de la recherche décentralisée (tags DHT + index local) (Phase 5).
- Stockage froid optionnel : décision figée par l'[ADR 0008](adr/0008-cold-storage-arweave.md) (Arweave, créateur-paie, découverte par tags CID) — implémentation différée (lots CS-a/CS-b).
- Lecture progressive par serveur HLS local : décision figée par l'[ADR 0009](adr/0009-progressive-hls-local-server.md), implémentée (contrat FFI v11).
- Provenance déclarée par publication : décision figée par l'[ADR 0010](adr/0010-declared-provenance.md), implémentée (feed v4, contrat FFI v12).
- Modération réputationnelle, listes signées distribuées par le réseau : décision figée par l'[ADR 0011](adr/0011-reputational-moderation.md) (remplace partiellement l'[ADR 0002](adr/0002-node-side-moderation.md)), implémentée (denylist v3, contrat FFI v13).
- Hygiène DHT : protocole Kademlia dédié et annonce par racine (segments non annoncés individuellement) : décision figée par l'[ADR 0012](adr/0012-dedicated-dht-and-root-providing.md), implémentée (contrat FFI inchangé).
- Découverte initiale : bootstraps compilés (liste vide au départ) + persistés, mDNS débrayable, transport DNS : décision figée par l'[ADR 0013](adr/0013-bootstrap-discovery.md), implémentée (contrat FFI v14).
- Persistance de la longue traîne : maintenance (réannonce + republication) intégrée au nœud, démon simplifié, seed opt-in de ce que je regarde, éviction à deux étages : décision figée par l'[ADR 0014](adr/0014-long-tail-persistence.md), implémentée (contrat FFI v15).
- Signalements pondérés par les clés de confiance : `ReportBook` à deux étages (rapporteurs de confiance = éditeurs de denylist souscrits, bornes séparées), reclassement à chaud à l'abonnement/désabonnement, CLI `reports [--by-channel] [--all]` : décision figée par l'[ADR 0015](adr/0015-trusted-reports.md), implémentée (contrat FFI inchangé, v15).
- Packaging & signature par OS (Phase 6).
- Seeding en arrière-plan : launchd / Windows Service / systemd user (Phase 4).
