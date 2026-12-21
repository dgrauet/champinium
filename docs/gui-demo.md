# Démo GUI à deux machines — publication → découverte → lecture à l'écran

Rejoue le critère MVP (`docs/mvp-demo.md`, déjà validé en CLI/localhost) avec
**deux machines physiques** et la **lecture dans l'app native**. C'est la
validation visuelle qui reste : catalogue réactif, clic « Lire », vidéo à
l'écran.

Rôles :

- **Machine A — créateur** : publie via `champinium-cli` (les fronts GUI n'ont
  pas d'UI d'ingestion — c'est un outil de créateur, volontairement CLI à ce
  stade). N'importe quel OS.
- **Machine B — spectateur** : l'app GUI (macOS, Windows ou Linux).

Prérequis réseau : les deux machines sur le **même LAN** (pas de NAT entre
elles — la traversée NAT par relais est testée par ailleurs), et le port TCP
choisi (4711 ci-dessous) autorisé en entrée sur A.

## 0. Récupérer les artefacts (release v0.6.0+)

Sur https://github.com/dgrauet/champinium/releases :

- Machine A : `champinium-tools-<os>` (contient `champinium-cli`).
- Machine B : `Champinium-macos.zip` **ou** `Champinium-windows-x86_64.zip`
  **ou** `Champinium-linux-x86_64.tar.gz`.

Ouverture sans signature payante (détails dans `docs/packaging.md`) :

- **macOS** — app : clic droit → Ouvrir → Ouvrir. Outils CLI téléchargés :
  retirer la quarantaine avant le premier lancement :
  `xattr -d com.apple.quarantine champinium-cli` (idem pour les autres binaires).
- **Windows** — SmartScreen : « Informations complémentaires » → « Exécuter
  quand même ».
- **Linux** — installer les dépendances du README embarqué (GTK4 + plugins
  GStreamer, dont `gstreamer1.0-libav` pour h264).

Machine A a besoin de **ffmpeg** (`brew install ffmpeg` / `winget install
ffmpeg` / `apt install ffmpeg`).

## 1. Machine A — publier une vidéo

Une vraie vidéo à soi, ou une vidéo de test :

```sh
ffmpeg -f lavfi -i "testsrc=duration=30:size=1280x720:rate=25" \
       -f lavfi -i "sine=frequency=440:duration=30" \
       -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest demo.mp4

./champinium-cli --data-dir ./machine-a \
    ingest demo.mp4 --listen /ip4/0.0.0.0/tcp/4711 \
    --title "Démo Champinium" --tag demo --tag nature \
    --provenance generated --tool sora
```

`--provenance` est **obligatoire** (ADR 0010, aucun défaut implicite) ;
`--tool` est répétable. Le badge **IA · sora** apparaît dans la liste du
catalogue des trois fronts pour cette publication.

Noter les deux lignes de sortie :

```
Manifeste HLS: bafkrei…
Adresse: /ip4/0.0.0.0/tcp/4711/p2p/12D3KooW…
```

Construire l'adresse à donner à B avec l'**IP LAN réelle** de A (`ipconfig
getifaddr en0` sur macOS, `ip a` sur Linux, `ipconfig` sur Windows) :

```
/ip4/<IP-LAN-de-A>/tcp/4711/p2p/<PeerId-de-A>
```

Laisser la commande tourner (elle sert le contenu et rediffuse le feed).

## 2. Machine B — l'app GUI

1. Lancer l'app. Vérifier l'en-tête : « nœud en ligne » + PeerId affiché, et
   le compteur « réseau : n pair(s) » qui progresse tout seul dans les
   quelques secondes qui suivent.
2. ✅ **Découverte automatique sur le même LAN (ADR 0013, mDNS)** : A et B
   étant sur le même réseau local, B **n'a rien à coller** — mDNS trouve A de
   lui-même (compteur de pairs à 1+, puis le catalogue). Le champ
   `/ip4/…/tcp/…/p2p/<peerid>` → **Connecter** reste disponible et utile
   quand mDNS est débrayé (réglage « Découverte sur le réseau local »), sur
   un réseau qui bloque le multicast, ou pour connecter deux machines qui ne
   sont pas sur le même LAN.
3. ✅ **Découverte réactive** : le catalogue apparaît de lui-même en ~1–3 s
   (aucun bouton à presser — c'est le flux d'événements du contrat v3).
   L'entrée montre « Démo Champinium » avec ses tags `demo · nature`.
4. ✅ **Recherche** : taper `nature` (ou `démo`) dans le champ de recherche —
   l'entrée est filtrée par titre/tag. Effacer pour revenir au catalogue.
5. ✅ **Lecture** : cliquer **Lire**. La vidéo démarre en quelques secondes,
   avant la fin du téléchargement ; la ligne « segments : x/y » progresse dans
   le lecteur natif (AVPlayer / MediaPlayerElement / GStreamer). Sauter à la
   fin de la vidéo (seek) redémarre en quelques secondes.

## 3. B est devenu seeder (persistance)

Avant de couper A, activer sur B — depuis le volet réglages de seed — la case
**« Conserver et resservir ce que je regarde »** (`seed_watched`, ADR 0014,
défaut désactivé) : B n'a **pas** besoin de s'abonner au channel de A pour ce
scénario, mais sans cette case cochée, un simple visionnage ne laisse plus
rien au blockstore de B (`seed-what-you-consume` a été retiré) — voir aussi
`docs/architecture.md` §6 bis. Un channel **souscrit** n'a pas besoin de cette
case : le seed proactif des abonnements suffit.

Pendant que B garde son app ouverte, **couper A** (Ctrl-C). Puis, au choix :

- **Depuis A** (ou une 3ᵉ machine), récupérer le contenu **depuis B** — il faut
  le PeerId de B (affiché dans l'en-tête de l'app) et son IP LAN :

  ```sh
  ./champinium-cli --data-dir ./verif \
      fetch-hls <Manifeste-HLS> \
      --peer /ip4/<IP-LAN-de-B>/tcp/<port-de-B>/p2p/<PeerId-de-B> \
      --out ./depuis-b
  ```

  ⚠️ L'app GUI écoute sur un **port aléatoire**. Pour un port fixe côté B,
  utiliser à la place le démon : `champinium-seed --data-dir <data-dir-app>
  --listen /ip4/0.0.0.0/tcp/4712` (le data dir de l'app est indiqué dans
  `docs/packaging.md` ; sur macOS : `~/Library/Application Support/Champinium`).
  Depuis l'ADR 0014, le démon n'est **plus nécessaire pour que B seede
  pendant que son app tourne** — la maintenance (réannonce des racines,
  republication des feeds) est intégrée au nœud et démarre dès que l'app
  écoute ; il reste utile uniquement pour continuer à servir **une fois
  l'app fermée**, ou ici pour fixer le port d'écoute.

- ✅ Si `fetch-hls` réussit avec A éteint : **le contenu a survécu à son
  publieur**, seedé par B via la case « Conserver et resservir ce que je
  regarde » constatée sur du vrai matériel.

## 4. Listes de modération (ADR 0011)

Sur les deux mêmes machines, valider la distribution réseau d'une denylist :

1. **Machine A — signer et publier une liste** :

   ```sh
   ./champinium-cli denylist sign \
       --key ./editeur.key --name "Démo" --seq 1 \
       --key-entry <PeerId-à-bannir> \
       --out ./demo-denylist.json
   ./champinium-cli --data-dir ./ingest denylist publish ./demo-denylist.json \
       --peer /ip4/<IP-LAN-de-A>/tcp/<port-de-A>/p2p/<PeerId-de-A>
   ```

2. **Machine B (app GUI ou CLI) — suivre l'éditeur** : coller le PeerId de la
   clé `editeur.key` (ou `champinium://denylist/<peerid>`) dans le volet
   « Listes de modération » → **Suivre** (ou `champinium-cli denylist follow
   <lien-ou-peerid> --peer <adresse-A>`).
3. ✅ **Suivi périodique** : dès la souscription (fetch immédiat), puis à
   chaque intervalle de suivi (5 min, `FOLLOW_INTERVAL`), le channel de
   l'émetteur banni disparaît des vues de B (Abonnements et Explorer), sans
   action supplémentaire côté B.
4. ✅ **Redémarrage hors ligne** : couper A, **fermer puis rouvrir** l'app de
   B. Le channel banni reste absent — le cache (`.denylists/<peerid>.json`)
   protège avant tout accès réseau.

## Grille de validation

| # | Critère | Constat attendu |
|---|---|---|
| 1 | A publie | CID du manifeste + adresse affichés |
| 2 | B la voit | catalogue apparaît **sans action**, titre + tags corrects |
| 3 | Recherche | filtre par titre et par tag |
| 4 | B la regarde | vidéo + son dans le lecteur natif, ~30 s |
| 4bis | Démarrage avant la fin | la vidéo démarre en quelques secondes, avant la fin du téléchargement ; « segments : x/y » progresse |
| 4ter | Seek vers la fin | sauter à la fin de la vidéo redémarre en quelques secondes |
| 5 | B seede | case « Conserver et resservir ce que je regarde » activée, `fetch-hls` depuis B réussit **avec A éteint** |
| 5bis *(bonus)* | Maintenance sans démon | B redémarre son app (sans `champinium-seed`) et se reconnecte (bootstrap, mDNS ou coller l'adresse de A) : elle resert toujours le contenu conservé une fois ce premier pair joint — la réannonce des racines démarre au premier `listen`, mais sa première passe réelle attend un pair connecté, jamais immédiate sur une table de routage vide (ADR 0014) |
| 6 | Modération visible *(bonus)* | un CID couvert par une denylist souscrite affiche « contenu bloqué par la modération » (pas une erreur technique) |

## CLI

Lecture progressive en ligne de commande, sans front GUI : `stream` ouvre la
session et imprime l'URL locale sur stdout (la progression va sur stderr) —
composable avec un lecteur qui accepte une URL HTTP :

```sh
champinium-cli --data-dir ./verif stream <Manifeste-HLS> --peer <ADRESSE_A> | xargs ffplay
```

Ctrl-C ferme la session (`close_stream`) et purge le cache de lecture.

## Dépannage

- **Catalogue vide après Connecter** : vérifier l'IP LAN (pas 127.0.0.1 ni
  0.0.0.0), le pare-feu de A (port 4711 entrant), et que la commande `ingest`
  de A tourne toujours. Le statut « connexion : … » en bas de l'app donne
  l'erreur typée (réseau vs entrée invalide).
- **mDNS ne trouve pas A** (compteur de pairs bloqué à 0) : réseau qui bloque
  le multicast (VPN, certains Wi-Fi invités, isolation client-à-client sur le
  point d'accès), ou réglage « Découverte sur le réseau local » désactivé sur
  B. Coller l'adresse manuellement (étape 2) reste la voie de repli — c'est
  aussi la seule validation deux-machines réelle du comportement mDNS, le
  test automatisé équivalent étant `#[ignore]` en CI (multicast bloqué sur
  les runners, ADR 0013).
- **Lecture noire / muette sur Linux** : plugins GStreamer manquants
  (`gstreamer1.0-libav`, `-plugins-good`, `-plugins-bad`).
- **« introuvable » au clic Lire** : A s'est arrêté avant que B ait récupéré —
  relancer l'étape 1 (le `--data-dir` conserve identité et contenu).
- Les deux machines gardent leur identité et leur cache entre lancements
  (répertoire de données durable par OS) : la démo est rejouable sans repartir
  de zéro.

Résultat attendu : les 5 lignes 1 à 5 cochées (obligatoires) → le critère MVP
est validé **en GUI sur matériel réel**, dernière réserve de la Phase 3
levée (à noter dans `docs/status.md` et le spec après la session). Les lignes
5bis et 6 sont des bonus qui approfondissent respectivement la persistance
sans démon (ADR 0014) et la visibilité de la modération — utiles à rejouer,
non requis pour clore le critère.
