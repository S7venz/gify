# gify

Un raccourci, une zone, un GIF dans le presse-papiers.

gify vit dans la barre système. Appuyez sur `Alt + Maj + G` (`⌥ ⇧ G` sur Mac), sélectionnez une zone de l'écran, et l'enregistrement démarre. À la fin, le GIF est enregistré sur le disque et copié dans le presse-papiers en tant que fichier : il se colle tel quel dans Discord, Slack, un ticket ou un README.

Rien n'est envoyé en ligne.

## Utilisation

| Geste | Effet |
| --- | --- |
| Raccourci | Ouvre la sélection |
| Glisser | Choisit la zone |
| Clic simple | Enregistre l'écran entier |
| `Espace` | Pause / reprise |
| `Entrée` ou raccourci | Arrête et crée le GIF |
| `Échap` | Annule |

L'arrêt est automatique après une durée choisie (1 à 60 s) ou manuel (5 min au plus). Le temps passé en pause n'apparaît pas dans le GIF.

Les fenêtres de gify (barre d'enregistrement, cadre, aperçu) sont exclues de la capture.

## Réglages

Clic sur l'icône de la barre système, puis **Réglages…**

- raccourci, mode d'arrêt, durée maximale ;
- images par seconde (10 à 30), largeur maximale, qualité des couleurs ;
- taille 1× sur écran haute densité (fichier quatre fois plus léger) ;
- copie automatique, aperçu après capture ;
- dossier d'enregistrement, apparence (système, sombre, clair), lancement à l'ouverture de session.

Dossier par défaut :

- Windows : `%APPDATA%\gify\captures`
- macOS : `~/Library/Application Support/gify/captures`
- Linux : `~/.local/share/gify/captures`

## Installation

Les exécutables sont produits par la CI pour chaque version, dans l'onglet *Releases* :

- Windows : `gify-windows-x64.exe`
- macOS : `gify-macos.zip` (application universelle Apple Silicon et Intel, macOS 12.3 ou plus)
- Linux : `gify-linux-x64`

Sur macOS, autorisez gify dans **Réglages Système › Confidentialité et sécurité › Enregistrement de l'écran** au premier lancement.

## Compiler

Rust 1.85 ou plus récent.

```sh
cargo build --release
```

Sur Linux, installez d'abord les en-têtes nécessaires (Debian / Ubuntu) :

```sh
sudo apt install pkg-config clang libclang-dev libgtk-3-dev libxdo-dev \
  libayatana-appindicator3-dev libxcb1-dev libxcb-randr0-dev libxkbcommon-dev \
  libwayland-dev libegl1-mesa-dev libgbm-dev libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev
```

Pour obtenir `gify.app` sur macOS :

```sh
scripts/bundle-macos.sh target/release/gify target/dist
```

## Fonctionnement

Un seul exécutable. Sans argument, il lance le démon de la barre système (icône, raccourci global, instance unique). La capture et les réglages tournent dans des processus courts lancés à la demande.

La capture passe par ScreenCaptureKit sur macOS et DXGI sur Windows. L'encodage GIF se fait pendant l'enregistrement, en parallèle : chaque image est réduite, seule la partie qui a changé est gardée, les images identiques sont fusionnées. Le fichier est prêt quelques millisecondes après l'arrêt.

Interface : Rust et egui, sans webview. Polices Geist et Geist Mono (SIL Open Font License, voir `assets/fonts/OFL.txt`).
