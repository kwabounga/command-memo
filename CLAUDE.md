# Command Memo

Launcher desktop "spotlight-style" pour stocker et retrouver des commandes (shell, SQL, etc.) qu'on ne tape pas assez souvent pour s'en souvenir par cœur.

## Résumé fonctionnel

- Fenêtre 500×400, sans décorations, transparente, always-on-top, cachée au démarrage.
- Activée par un raccourci global (défaut `CmdOrControl+Alt+Space`, surchargeable — voir plus bas) ou via l'icône de tray. Se positionne sur l'écran sous le curseur (sauf sous Wayland, voir plus bas).
- Deux types d'entrées :
  - **Command** : texte brut, copié tel quel dans le clipboard.
  - **Template** : contenu avec des `{{placeholders}}` résolus avant copie, coloration syntaxique (highlight.js) selon un `type` (langage).
- Les entrées sont groupées par **icon** (qui fait office de catégorie/tag).
- **Workspaces** : scoping optionnel ; `workspace_id = NULL` = visible dans tous les workspaces ("🌐 Global").
- **Presse-papier partagé** (optionnel, `clipboard_enabled`) : envoi/récupération de texte entre postes via un dossier réseau commun, entrées chiffrées — voir section dédiée plus bas.

## Stack technique

- **Frontend** : SvelteKit (Svelte 5) en mode SPA (`@sveltejs/adapter-static`), TypeScript, Vite, UI Sveltestrap/Bootstrap, highlight.js.
- **Backend** : Tauri v2 (Rust). Logique principale dans `src-tauri/src/main.rs`, presse-papier partagé dans `src-tauri/src/clipboard_share.rs`.
  - `src-tauri/src/lib.rs` est du **boilerplate de template inutilisé** (contient un `greet` et un `run()` jamais appelés) — ignorer ce fichier.
- **Persistance** : SQLite via `tauri-plugin-sql`, accédé **directement depuis le frontend** en SQL brut (`src/lib/db.ts`). Pas de couche CRUD côté Rust.
- Commandes Rust exposées au frontend : `get_user_icon_dir`, `list_user_icons` (gestion des icônes SVG custom déposées par l'utilisateur), et `share_push`/`share_list`/`share_delete`/`share_enabled`/`share_take_pending_pick` (presse-papier partagé). Ce sont des commandes de l'app (pas de plugin) : pas besoin d'entrée dans `capabilities/main.json` tant que `build.rs` ne déclare pas d'`AppManifest`.

## Fichiers clés

| Fichier | Rôle |
|---|---|
| `src/routes/+page.svelte` | Toute l'UI/logique principale (recherche, grille, panneau d'ajout, modals, raccourcis clavier) |
| `src/lib/db.ts` | Toute la couche SQL (CRUD commands/templates/workspaces, export/import, reset) |
| `src/lib/types.ts` | Types `Command`, `Template`, `TemplateParams`, `Workspace`, `CmdItem`, `ShareEntry`, `ShareList` |
| `src/lib/components/*.svelte` | `CommandForm`, `TemplateForm`, `TemplateParamsManager`, `CategoryHeader`, `IconSelect`, `WorkspaceDropdown`, `BaseModal`, `ClipboardPicker` (liste du presse-papier partagé) |
| `src/lib/stores/workspace.ts` | Store du workspace courant + constante `GLOBAL_WORKSPACE` |
| `src/lib/iconResolver.ts`, `src/lib/icons.ts` | Résolution des icônes (bundlées dans `static/assets/svg/` ou custom via `get_user_icon_dir`) |
| `src/lib/styles/global.css` | Styles globaux (grille de commandes, cards, tabs...) importés depuis `+layout.svelte` — pas de `<style>` dans `+layout.svelte` lui-même (il ne rend qu'un `<slot/>`, rien à scoper localement) |
| `src/lib/updater.ts`, `src/lib/stores/updater.ts` | Check/apply de mise à jour (`checkForUpdate`, `applyUpdate`) et store associé — voir section "Mises à jour automatiques" |
| `src-tauri/src/main.rs` | Chargement de `config.json`, migrations SQL versionnées, raccourcis globaux, routage des args CLI (`--clip-push`/`--clip-pick`), tray, positionnement fenêtre |
| `src-tauri/src/clipboard_share.rs` | Presse-papier partagé : `ShareStore` (push/list/delete/purge, chiffrement), commandes Tauri `share_*`, push du presse-papier local + notification ; tests unitaires |
| `src-tauri/tauri.conf.json` | Config fenêtre / CSP / plugins / bundle (targets, `createUpdaterArtifacts`) / `plugins.updater` |
| `src-tauri/capabilities/main.json` | Seule capability réellement active (`tauri.conf.json` ne référence que `"main"`, pas `"default"`) — toute permission ACL (y compris `core:*`) doit être ajoutée ici, pas dans `default.json` |

## Modèle de données (SQLite, `commands.db`)

```sql
commands        (id, name, description, command, icon, workspace_id)
workspaces      (id, name UNIQUE, last_used)
templates       (id, name, description, content, icon, workspace_id, type)
template_params (id, template_id, name, type, placeholder, description)
```

Migrations versionnées dans `main.rs` (v1 → v4) via `tauri_plugin_sql::Migration`. Pas de `created_at`/`updated_at` ; seul `workspaces.last_used` existe (timestamp du dernier workspace actif).

## Commandes de dev

```bash
npm run dev            # vite dev (frontend seul, web)
npm run tauri dev      # app desktop complète
npm run build          # build frontend
npm run tauri build    # build desktop (msi/deb/rpm/appimage)
npm run check          # svelte-check
npm run check:watch
```

Il n'existe **pas** de script `lint`, `test`, ni `start` — le `README.md` en mentionne mais ils n'existent pas dans `package.json` (reliquat d'un template React copié-collé, à ne pas suivre pour ces sections).

## Limitation Wayland (Linux)

Trois comportements diffèrent sous Wayland (confirmé sur GNOME) par rapport à Windows/macOS/X11 — ce sont des restrictions de la plateforme, pas des bugs de l'app :

- **Raccourci global** : `global-hotkey` (via `tauri-plugin-global-shortcut`) n'implémente que le grab X11 (`XGrabKey`, cf. `platform_impl/x11/mod.rs` du crate). Sous Wayland, le compositeur ne relaie pas les événements clavier globaux aux apps tierces, même via XWayland — le raccourci configuré dans `config.json` ne se déclenche donc jamais.
- **Position par rapport au curseur** : `tao` (lib de fenêtrage de Tauri) renvoie `(0, 0)` en dur pour `cursor_position()` dès qu'il détecte Wayland (`platform_impl/linux/util.rs`) — Wayland n'expose pas la position globale du curseur par design.
- **`set_position` sans effet** : le compositeur ignore toute demande de placement absolu d'un client Wayland (pas de coordonnées globales exposées à l'appli, contrairement à X11). Seul `set_size` a un effet ; le placement à l'écran est décidé entièrement par le compositeur (il centre le nouveau toplevel sur l'écran actif — celui qui a le focus clavier au moment du `show()`).

**Fix appliqué** (`src-tauri/src/main.rs`) :
- `is_wayland()` détecte la session via `WAYLAND_DISPLAY`.
- `show_on_active_monitor` : sous Wayland, saute `monitor_from_cursor` et utilise `first_available_monitor` (premier élément de `available_monitors()`) pour le *premier* affichage — **pas** `window.primary_monitor()` : celui-ci repose sur `gdk_display_get_primary_monitor()`, qui renvoie toujours `None` côté GDK/Wayland (pas de notion de moniteur "primaire" dans le protocole lui-même). Cette taille est volontairement approximative (on ne sait pas encore sur quel écran le compositeur va poser la fenêtre) — c'est le mécanisme ci-dessous qui la corrige.
- `PENDING_WAYLAND_RESIZE` (`AtomicBool`) + handler `WindowEvent::Focused(true)` : une fois la fenêtre effectivement mappée par le compositeur (c'est le premier moment où `current_monitor()` devient fiable — `current_monitor()`/`primary_monitor()` renvoient `None` tant que la fenêtre est cachée), `resize_to_current_monitor` compare la taille réelle de l'écran actif à la taille actuelle de la fenêtre. Si ça diffère : **cache la fenêtre, la redimensionne pendant qu'elle est cachée, puis la réaffiche** (`hide` → `set_size` → `show` → `set_focus`). Un simple `set_size` sans ce cycle hide/show ne suffit pas : comme `set_position` ne fait rien, le coin haut-gauche reste figé sur le mauvais centrage initial (fait avec la mauvaise taille), et un `set_size` seul fait juste grossir/rétrécir depuis ce point fixe — d'où un cadrage décalé (repéré empiriquement : décalage = moitié de la différence de dimensions entre les deux écrans). Réafficher force le compositeur à recentrer, et une fenêtre à la taille exacte de l'écran se recentre pile sur `(0,0)`.
- Ajout de `tauri-plugin-single-instance` (premier plugin enregistré dans `main()`) : relancer le binaire alors qu'une instance tourne déjà appelle `toggle_main_window` sur l'instance existante (ou, avec `--clip-push`/`--clip-pick`, l'action correspondante — voir section "Presse-papier partagé") au lieu d'ouvrir une 2e fenêtre. Ça permet, sous Wayland, de lier un raccourci clavier **au niveau du bureau** (ex. GNOME Custom Shortcut exécutant `/usr/bin/command-memo`) pour retrouver le toggle show/hide — voir le README, section "Raccourci clavier sous Linux/Wayland".
- `toggle_main_window` factorise la logique show/hide, utilisée à la fois par le handler du raccourci global (Windows/macOS/X11) et par le callback single-instance (tous OS).

## Points d'attention

- Tests : uniquement Rust (`cargo test` dans `src-tauri/`) — `clipboard_share.rs` (stockage, chiffrement, purge, sécurité des ids) et `main.rs` (parsing des args, identifiant d'app, ordre de recherche de la config). Aucun framework de test JS.
- UI et commentaires majoritairement en français ; noms de types/champs en anglais.
- Le `README.md` a été réécrit et vérifié (sections "utilisateur final" vs "développement" séparées) — fiable à jour, contrairement à ce qui a longtemps été le cas.
- Warning console au lancement sous Linux : `libayatana-appindicator is deprecated. Please use libayatana-appindicator-glib...` — vient de la lib système `libayatana-appindicator3` chargée par le crate `tray-icon` (dépendance Tauri, feature `tray-icon`), pas de notre code. Non actionnable côté app (la lib alternative `-glib` n'est même pas packagée sur les distros courantes actuellement) — purement cosmétique, à ignorer.

## Mises à jour automatiques

Basé sur `tauri-plugin-updater` (mode "static JSON") :

- Check silencieux au démarrage (`checkForUpdate()` dans `src/lib/updater.ts`, appelé depuis `onMount` dans `src/routes/+page.svelte`), pas de popup bloquante. Si une MAJ est trouvée, un petit badge 🔔 apparaît à côté de la barre de recherche (`$updateInfo.available`, store `src/lib/stores/updater.ts`) ; au clic, confirmation via `@tauri-apps/plugin-dialog` puis `update.downloadAndInstall()` + `relaunch()` (`@tauri-apps/plugin-process`).
- Le endpoint du manifest est `plugins.updater.endpoints` dans `src-tauri/tauri.conf.json` : pointe sur `https://github.com/kwabounga/command-memo/releases/latest/download/latest.json`, généré automatiquement à chaque release taguée par `tauri-apps/tauri-action` (voir `.github/workflows/tauri-build.yml`, job `release`).
- **Limitation Linux** : le plugin ne sait auto-updater que le format **AppImage** — pas les `.deb`/`.rpm`. `bundle.targets` inclut donc `appimage` en plus de `msi`/`deb`/`rpm` ; les utilisateurs deb/rpm gardent une mise à jour manuelle (retélécharger le paquet), seuls ceux qui utilisent l'AppImage bénéficient de l'auto-update. Sous Windows, `msi` est bien supporté par l'updater — **validé en conditions réelles** (cycle complet check → badge → confirmation → download → install → relaunch).
- Signature : la clé privée de signature (générée via `tauri signer generate`, jamais commitée) est stockée dans les secrets GitHub du repo, en **Repository secrets** (pas *Environment secrets*, qui ne sont jamais injectés puisque les jobs du workflow ne déclarent pas d'`environment:`) : `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` ; la clé publique correspondante est dans `plugins.updater.pubkey` (`tauri.conf.json`).
- `relaunch()` (`@tauri-apps/plugin-process`) nécessite son propre plugin Rust (`tauri-plugin-process`) **et** la permission `process:default` dans `capabilities/main.json` — installer seulement le package JS ne suffit pas (erreur runtime silencieuse type "Command plugin:process|restart not allowed by ACL" sinon).
- macOS reste hors scope (le CI ne le build pas).
- **3 variantes buildées par release taguée** (voir `.github/workflows/tauri-build.yml`, jobs `release`/`release-linux-latest`) : Windows `msi`/Linux `deb`/`rpm`/`appimage` sur `ubuntu-22.04` (wired dans `latest.json`, auto-update actif), + un 3e AppImage "bleeding-edge" buildé sur `ubuntu-latest` et publié sous un nom distinct (`productName` patché en "Command memo Latest" pour ce job) — **volontairement non wired dans `latest.json`** (le manifest updater ne gère qu'une URL par plateforme), téléchargement manuel uniquement. Voir section suivante pour le pourquoi.

## Limitation AppImage sur systèmes Linux très récents (GTK bundlé trop vieux)

Sur du matériel/OS très récent (confirmé : GPU AMD "Granite Ridge"/Zen 5 + Ubuntu 26.04, GTK3 système 3.24.52), **toute** AppImage produite par un runner GitHub Actions (testé : `ubuntu-22.04`, `ubuntu-24.04`, `ubuntu-latest` — tous identiques) plante au rendu : le process principal démarre et affiche la fenêtre/tray normalement, mais le **WebProcess** (sous-process WebKitGTK qui peint réellement le DOM) crashe avec `Could not create default EGL display: EGL_BAD_PARAMETER. Aborting...`, laissant une fenêtre vide. Symptôme annexe convergent : `libgvfscommon.so: undefined symbol: g_variant_builder_init_static` (une lib **système** qui échoue à se lier contre le glib **bundlé**, plus ancien).

Root cause identifiée par extraction manuelle de l'AppImage (`--appimage-extract`) et comparaison de versions : `linuxdeploy-plugin-gtk` bundle GTK3 **3.24.41** dans l'AppImage (capturé sur le runner CI), largement derrière la version système de la machine affectée (3.24.52). Le code de négociation EGL/Wayland vit dans GDK (GTK3), pas dans webkit2gtk — d'où le crash dès que le GTK bundlé est trop vieux pour le compositeur/Mesa/GPU de la machine hôte.

Pistes déjà **écartées** (testées, sans effet) :
- `WEBKIT_DISABLE_DMABUF_RENDERER=1`, `LIBGL_ALWAYS_SOFTWARE=1`, `WEBKIT_DISABLE_COMPOSITING_MODE=1` (variables d'env au lancement)
- Contourner le hack `GDK_BACKEND=x11` forcé par `linuxdeploy-plugin-gtk.sh` (le hook source dans `AppRun`, en le re-sourçant puis en réexportant `GDK_BACKEND=wayland` derrière) — même erreur
- Changer la base du runner CI (22.04 → 24.04 → latest) — même erreur sur les trois

Seul un **build fait directement sur la machine affectée** (capturant ses propres libs à jour) fonctionne correctement — confirmé empiriquement. Aucun runner GitHub Actions hébergé n'a actuellement un GTK3/glib assez récent pour ce type de matériel bleeding-edge. Le `.deb`/`.rpm` ne sont **pas** concernés (ils utilisent les libs système, jamais de GTK bundlé) — c'est pourquoi le fallback recommandé pour un utilisateur touché par ce problème est de rester sur `.deb`/`.rpm` (mise à jour manuelle) plutôt que l'AppImage.

Piste non tentée (jugée disproportionnée pour un cas isolé) : builder dans un conteneur CI basé sur une distro rolling-release (Arch, Debian testing) pour capturer un GTK/glib nettement plus récent qu'une Ubuntu LTS figée.

## Emplacements runtime (utilisateur)

- Linux : `~/.local/share/com.jychaillou.command-memo/` (icônes custom dans `icons/`)
- DB SQLite : `~/.config/com.jychaillou.command-memo/commands.db`
- `config.json` optionnel (`shortcut`, `offset_x`, `offset_y`, clés `clipboard_*`), cherché dans l'ordre : dossier de config de l'app (`~/.config/com.jychaillou.command-memo/`, `%APPDATA%\com.jychaillou.command-memo\`), à côté de l'exécutable, puis répertoire courant. Le chemin retenu est logué (`⚙️ config : …`).
  - La config est lue (`Lazy` `CONFIG`) **avant** l'init de Tauri (pour construire le store du presse-papier passé à `.manage()`), donc sans `app.path()` : le chemin est recalculé via `dirs::config_dir()` + la constante `APP_IDENTIFIER`, dupliquée depuis `tauri.conf.json` — un test (`app_identifier_matches_tauri_conf`) casse si les deux divergent.
  - Historique : avant, seul le répertoire courant était lu ; sous Linux le lanceur `.desktop` n'a pas de `Path=`, d'où un cwd = `$HOME` (et des utilisateurs qui ont un `~/config.json`, toujours pris en compte en dernier recours).

## Presse-papier partagé

Copier/coller entre postes (cas d'origine : Linux GNOME/Wayland ↔ Windows, où Deskflow/Input Leap gèrent mal le presse-papier) via un dossier réseau commun. Détail utilisateur (config, raccourcis GNOME, montage) dans le README.

- **Stockage** (`ShareStore`) : un fichier par entrée, `<epoch_ms>-<hostname>.w2l`, contenu `MAGIC "W2L1" | salt(16) | nonce(12) | ChaCha20-Poly1305(JSON {host, ts, text})`, magic en AAD. Écriture `.tmp` + rename (atomique), pas de SQLite sur SMB (verrous peu fiables).
- **Clé** : Argon2id(passphrase, salt). Chaque instance tire **un** salt au démarrage pour toutes ses écritures, et les clés dérivées sont mises en cache par salt → `list()` ne fait qu'une dérivation par instance émettrice, pas une par fichier. Argon2 est compilé en `opt-level = 3` même en dev (`[profile.dev.package.argon2]` dans `Cargo.toml`), sinon `cargo test`/`tauri dev` sont très lents.
- **Purge** (à chaque push) : par âge et par nombre, basée sur le ts du **nom de fichier** — sans déchiffrer, donc elle purge aussi les entrées d'une autre passphrase. Supprime aussi les `.tmp` de plus d'une heure.
- `list()` renvoie `{entries, unreadable}` : `unreadable` > 0 sans aucune entrée lisible = passphrase différente entre postes (message dédié dans le picker).
- `delete(id)` valide l'id (`<chiffres>-<[A-Za-z0-9_]+>`) : protège contre les chemins arbitraires venant du frontend. Le hostname est assaini sur le même alphabet (le `-` est le séparateur).
- Le dossier n'est **jamais créé** par l'app : s'il manque (partage non monté), erreur « Partage inaccessible » plutôt que d'écrire en local à la place du point de montage.
- **Envoi** (`push_local_clipboard`) : lecture du presse-papier côté Rust (`tauri-plugin-clipboard-manager` → arboard), **sans afficher de fenêtre**. Vérifié sous GNOME/Wayland : arboard essaie d'abord `wlr-data-control` (non supporté par Mutter), puis bascule sur X11 via XWayland, dont le pont de presse-papier de Mutter fonctionne sans focus. Le retour passe par une notification système (`tauri-plugin-notification`, appelé seulement côté Rust → pas de permission ACL) puisque la fenêtre reste cachée.
- **Déclenchement** : raccourcis globaux `clipboard_push_shortcut`/`clipboard_pick_shortcut` (Windows/macOS/X11) ; sous Wayland, raccourcis GNOME lançant `command-memo --clip-push`/`--clip-pick`, routés par le callback single-instance (et par `setup` si c'est le premier lancement).
- **Picker** : `show_clip_picker` affiche la fenêtre, positionne `PENDING_PICK` et émet `clip-pick`. Le frontend consomme le flag (`share_take_pending_pick`) à la réception de l'event **et au montage** : au premier lancement avec `--clip-pick`, l'event part avant que la page écoute.
- Pendant que le picker est ouvert, `handleKeydown` et `focusInput` de `+page.svelte` sont neutralisés (le picker gère ses touches et son focus).
- Capture automatique des copies (prévue initialement pour Windows) : **écartée volontairement** — l'utilisateur préfère choisir explicitement ce qu'il envoie.
