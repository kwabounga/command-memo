//! Presse-papier partagé entre postes via un dossier commun (partage SMB).
//!
//! Couche stockage uniquement : enregistrer, lister, supprimer et purger des
//! entrées chiffrées. Le câblage Tauri (commandes, raccourcis, UI) vient après.
//!
//! Format sur disque — un fichier par entrée, `<epoch_ms>-<hostname>.w2l` :
//!
//! ```text
//! MAGIC (4) | salt (16) | nonce (12) | ciphertext ChaCha20-Poly1305 (JSON {host, ts, text})
//! ```
//!
//! La clé est dérivée de la passphrase commune par Argon2id avec le `salt`
//! stocké dans l'en-tête. Chaque `ShareStore` tire un salt aléatoire à sa
//! création et l'utilise pour toutes ses écritures : un lecteur n'a donc qu'une
//! dérivation Argon2 à faire par instance émettrice (mise en cache), pas une
//! par fichier. Pas de SQLite sur SMB : les verrous y sont peu fiables, alors
//! qu'un fichier écrit en `.tmp` puis renommé est atomique.

use argon2::Argon2;
use chacha20poly1305::aead::{rand_core::RngCore, Aead, AeadCore, KeyInit, OsRng, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 4] = b"W2L1";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = MAGIC.len() + SALT_LEN + NONCE_LEN;
const EXTENSION: &str = "w2l";
const TMP_EXTENSION: &str = "tmp";
/// Au-delà, le fichier est ignoré à la lecture (et refusé à l'écriture) :
/// évite de charger un énorme fichier corrompu/étranger en mémoire.
const MAX_FILE_SIZE: u64 = 16 * 1024 * 1024;
/// Un `.tmp` plus vieux que ça est un reste d'écriture interrompue.
const STALE_TMP_AGE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Nom du fichier sans extension : identifiant passé à `delete`.
    pub id: String,
    pub host: String,
    /// Epoch en millisecondes.
    pub ts: u64,
    pub text: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ListResult {
    /// Triées de la plus récente à la plus ancienne.
    pub entries: Vec<Entry>,
    /// Fichiers `.w2l` présents mais indéchiffrables (autre passphrase,
    /// fichier corrompu…). Permet à l'UI d'afficher "passphrase incorrecte ?"
    /// quand tout est illisible.
    pub unreadable: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Retention {
    pub max_age: Option<Duration>,
    pub max_entries: Option<usize>,
}

#[derive(Debug)]
pub enum ShareError {
    /// Dossier de partage absent / non monté / inaccessible.
    Unreachable(PathBuf, io::Error),
    Io(io::Error),
    InvalidId(String),
    TooLarge(usize),
    Crypto,
}

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShareError::Unreachable(p, e) => {
                write!(f, "Partage inaccessible ({}) : {e}", p.display())
            }
            ShareError::Io(e) => write!(f, "Erreur d'accès au partage : {e}"),
            ShareError::InvalidId(id) => write!(f, "Identifiant d'entrée invalide : {id}"),
            ShareError::TooLarge(n) => write!(f, "Texte trop volumineux ({n} octets)"),
            ShareError::Crypto => write!(f, "Erreur de chiffrement"),
        }
    }
}

impl std::error::Error for ShareError {}

impl From<io::Error> for ShareError {
    fn from(e: io::Error) -> Self {
        ShareError::Io(e)
    }
}

// Pour pouvoir renvoyer l'erreur telle quelle depuis une commande Tauri.
impl Serialize for ShareError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

pub type Result<T> = std::result::Result<T, ShareError>;

/// Contenu chiffré d'une entrée (l'`id` n'est pas stocké : c'est le nom du fichier).
#[derive(Serialize, Deserialize)]
struct StoredEntry {
    host: String,
    ts: u64,
    text: String,
}

pub struct ShareStore {
    dir: PathBuf,
    host: String,
    passphrase: String,
    retention: Retention,
    write_salt: [u8; SALT_LEN],
    keys: Mutex<HashMap<[u8; SALT_LEN], Key>>,
}

impl ShareStore {
    pub fn new(
        dir: impl Into<PathBuf>,
        passphrase: impl Into<String>,
        host: impl Into<String>,
        retention: Retention,
    ) -> Self {
        let mut write_salt = [0u8; SALT_LEN];
        OsRng.fill_bytes(&mut write_salt);
        ShareStore {
            dir: dir.into(),
            host: sanitize_host(&host.into()),
            passphrase: passphrase.into(),
            retention,
            write_salt,
            keys: Mutex::new(HashMap::new()),
        }
    }

    /// Chiffre et écrit `text` dans une nouvelle entrée, puis applique la rétention.
    pub fn push(&self, text: &str) -> Result<Entry> {
        if text.len() as u64 > MAX_FILE_SIZE - 1024 {
            return Err(ShareError::TooLarge(text.len()));
        }
        self.check_dir()?;

        // Deux push dans la même milliseconde depuis le même hôte : on décale
        // le ts plutôt que d'écraser l'entrée existante.
        let mut ts = now_ms();
        let (id, path) = loop {
            let id = format!("{ts}-{}", self.host);
            let path = self.entry_path(&id);
            if !path.exists() {
                break (id, path);
            }
            ts += 1;
        };

        let payload = StoredEntry {
            host: self.host.clone(),
            ts,
            text: text.to_string(),
        };
        let plain = serde_json::to_vec(&payload).map_err(|_| ShareError::Crypto)?;
        let data = self.encrypt(&plain)?;

        let tmp = self.dir.join(format!("{id}.{TMP_EXTENSION}"));
        let write = || -> io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?;
            fs::rename(&tmp, &path)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }

        // Une purge ratée ne doit pas faire échouer le push, qui a réussi.
        let _ = self.purge_at(ts);

        Ok(Entry {
            id,
            host: payload.host,
            ts,
            text: payload.text,
        })
    }

    /// Liste et déchiffre les entrées, de la plus récente à la plus ancienne.
    /// Les fichiers illisibles sont ignorés (et comptés dans `unreadable`).
    pub fn list(&self) -> Result<ListResult> {
        let mut result = ListResult::default();
        for (id, _ts, path) in self.scan()? {
            match self.read_entry(&id, &path) {
                Some(entry) => result.entries.push(entry),
                None => result.unreadable += 1,
            }
        }
        // `scan` trie déjà par ts du nom de fichier ; on retrie sur le ts
        // authentifié (contenu chiffré), qui fait foi.
        result
            .entries
            .sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.id.cmp(&a.id)));
        Ok(result)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        if !is_valid_id(id) {
            return Err(ShareError::InvalidId(id.to_string()));
        }
        self.check_dir()?;
        match fs::remove_file(self.entry_path(id)) {
            Ok(()) => Ok(()),
            // Déjà supprimée (par l'autre poste, ou par une purge) : pas une erreur.
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Applique la rétention. Renvoie le nombre d'entrées supprimées.
    /// (En prod, la purge passe par `push` ; gardé pour les tests.)
    #[allow(dead_code)]
    pub fn purge(&self) -> Result<usize> {
        self.purge_at(now_ms())
    }

    /// Rétention basée sur le ts du nom de fichier (pas besoin de déchiffrer :
    /// on purge aussi ce qui a été écrit avec une autre passphrase).
    fn purge_at(&self, now: u64) -> Result<usize> {
        let entries = self.scan()?; // triées desc
        let cutoff = self
            .retention
            .max_age
            .map(|age| now.saturating_sub(age.as_millis() as u64));
        let mut removed = 0;
        for (i, (_id, ts, path)) in entries.iter().enumerate() {
            let too_old = cutoff.is_some_and(|c| *ts < c);
            let too_many = self.retention.max_entries.is_some_and(|max| i >= max);
            if (too_old || too_many) && fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
        self.remove_stale_tmp();
        Ok(removed)
    }

    /// `(id, ts, chemin)` des fichiers `.w2l` au nom valide, triés par ts desc.
    fn scan(&self) -> Result<Vec<(String, u64, PathBuf)>> {
        let rd = fs::read_dir(&self.dir)
            .map_err(|e| ShareError::Unreachable(self.dir.clone(), e))?;
        let mut out = Vec::new();
        for dirent in rd.flatten() {
            let path = dirent.path();
            if path.extension().and_then(|e| e.to_str()) != Some(EXTENSION) {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Some(ts) = parse_id(id) {
                out.push((id.to_string(), ts, path));
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        Ok(out)
    }

    fn read_entry(&self, id: &str, path: &Path) -> Option<Entry> {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_SIZE {
            return None;
        }
        let data = fs::read(path).ok()?;
        let plain = self.decrypt(&data)?;
        let p: StoredEntry = serde_json::from_slice(&plain).ok()?;
        Some(Entry {
            id: id.to_string(),
            host: p.host,
            ts: p.ts,
            text: p.text,
        })
    }

    fn remove_stale_tmp(&self) {
        let Ok(rd) = fs::read_dir(&self.dir) else {
            return;
        };
        for dirent in rd.flatten() {
            let path = dirent.path();
            if path.extension().and_then(|e| e.to_str()) != Some(TMP_EXTENSION) {
                continue;
            }
            let stale = dirent
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_TMP_AGE);
            if stale {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn check_dir(&self) -> Result<()> {
        match fs::metadata(&self.dir) {
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(ShareError::Unreachable(
                self.dir.clone(),
                io::Error::new(io::ErrorKind::Other, "ce n'est pas un dossier"),
            )),
            Err(e) => Err(ShareError::Unreachable(self.dir.clone(), e)),
        }
    }

    fn entry_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.{EXTENSION}"))
    }

    fn key_for(&self, salt: &[u8; SALT_LEN]) -> Option<Key> {
        let mut cache = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(k) = cache.get(salt) {
            return Some(*k);
        }
        let mut key = Key::default();
        Argon2::default()
            .hash_password_into(self.passphrase.as_bytes(), salt, &mut key)
            .ok()?;
        cache.insert(*salt, key);
        Some(key)
    }

    fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        let key = self.key_for(&self.write_salt).ok_or(ShareError::Crypto)?;
        let cipher = ChaCha20Poly1305::new(&key);
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
        // Le magic est authentifié (AAD) : un fichier d'un autre format/version
        // ne peut pas être pris pour une entrée valide.
        let ct = cipher
            .encrypt(&nonce, Payload { msg: plain, aad: MAGIC })
            .map_err(|_| ShareError::Crypto)?;
        let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.write_salt);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    fn decrypt(&self, data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < HEADER_LEN || &data[..MAGIC.len()] != MAGIC {
            return None;
        }
        let salt: [u8; SALT_LEN] = data[MAGIC.len()..MAGIC.len() + SALT_LEN].try_into().ok()?;
        let nonce = Nonce::from_slice(&data[MAGIC.len() + SALT_LEN..HEADER_LEN]);
        let key = self.key_for(&salt)?;
        ChaCha20Poly1305::new(&key)
            .decrypt(
                nonce,
                Payload {
                    msg: &data[HEADER_LEN..],
                    aad: MAGIC,
                },
            )
            .ok()
    }
}

// ---------------------------------------------------------------------------
// Intégration Tauri
// ---------------------------------------------------------------------------

/// État géré par Tauri : `None` si la feature est désactivée ou mal configurée.
pub struct ClipState(pub Option<Arc<ShareStore>>);

/// Événements émis vers le frontend.
pub const EVENT_PICK: &str = "clip-pick";
pub const EVENT_PUSHED: &str = "clip-pushed";

/// Résultat d'un push déclenché par raccourci (payload de `clip-pushed`).
#[derive(Debug, Clone, Serialize)]
pub struct PushOutcome {
    pub ok: bool,
    pub message: String,
}

/// Mis à `true` quand le backend demande le picker. Le frontend le consomme
/// à la réception de `clip-pick` *et* au montage : au premier lancement avec
/// `--clip-pick`, l'événement part avant que la page n'écoute.
pub static PENDING_PICK: AtomicBool = AtomicBool::new(false);

#[tauri::command]
pub fn share_enabled(state: tauri::State<'_, ClipState>) -> bool {
    state.0.is_some()
}

#[tauri::command]
pub fn share_take_pending_pick() -> bool {
    PENDING_PICK.swap(false, Ordering::SeqCst)
}

fn store_from(state: &ClipState) -> std::result::Result<Arc<ShareStore>, String> {
    state
        .0
        .clone()
        .ok_or_else(|| "Presse-papier partagé désactivé (voir config.json)".to_string())
}

// Les accès au partage (SMB) peuvent bloquer plusieurs secondes : on les sort
// du thread principal pour ne pas figer l'UI.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> std::result::Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn share_push(
    state: tauri::State<'_, ClipState>,
    text: String,
) -> std::result::Result<Entry, String> {
    let store = store_from(&state)?;
    blocking(move || store.push(&text)).await
}

#[tauri::command]
pub async fn share_list(
    state: tauri::State<'_, ClipState>,
) -> std::result::Result<ListResult, String> {
    let store = store_from(&state)?;
    blocking(move || store.list()).await
}

#[tauri::command]
pub async fn share_delete(
    state: tauri::State<'_, ClipState>,
    id: String,
) -> std::result::Result<(), String> {
    let store = store_from(&state)?;
    blocking(move || store.delete(&id)).await
}

/// Lit le presse-papier local et le pousse sur le partage, hors thread
/// principal. La fenêtre reste cachée pendant un push : le résultat est donc
/// signalé par une notification système (et émis en `clip-pushed`).
pub fn push_local_clipboard(app: &tauri::AppHandle) {
    use tauri::{Emitter, Manager};
    use tauri_plugin_clipboard_manager::ClipboardExt;
    use tauri_plugin_notification::NotificationExt;

    let app = app.clone();
    std::thread::spawn(move || {
        let outcome = (|| -> std::result::Result<String, String> {
            let store = store_from(&app.state::<ClipState>())?;
            let text = app
                .clipboard()
                .read_text()
                .map_err(|e| format!("Lecture du presse-papier impossible : {e}"))?;
            if text.is_empty() {
                return Err("Presse-papier vide".to_string());
            }
            let entry = store.push(&text).map_err(|e| e.to_string())?;
            Ok(format!("Envoyé ({} caractères)", entry.text.chars().count()))
        })();
        let outcome = match outcome {
            Ok(message) => PushOutcome { ok: true, message },
            Err(message) => PushOutcome { ok: false, message },
        };
        if outcome.ok {
            println!("📋 clip-push : {}", outcome.message);
        } else {
            eprintln!("⚠️ clip-push : {}", outcome.message);
        }
        let _ = app
            .notification()
            .builder()
            .title(if outcome.ok {
                "📋 Presse-papier partagé"
            } else {
                "⚠️ Presse-papier partagé"
            })
            .body(&outcome.message)
            .show();
        let _ = app.emit(EVENT_PUSHED, outcome);
    });
}

/// Nom d'hôte de la machine, nettoyé pour servir dans un nom de fichier.
pub fn local_hostname() -> String {
    sanitize_host(&gethostname::gethostname().to_string_lossy())
}

/// Garde `[A-Za-z0-9_]`, remplace le reste par `_` (y compris `-`, qui sert
/// de séparateur entre ts et hôte dans le nom de fichier).
fn sanitize_host(host: &str) -> String {
    let s: String = host
        .chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    if s.is_empty() {
        "unknown".to_string()
    } else {
        s
    }
}

/// `<ts>-<host>` → `Some(ts)`. Sert aussi de garde-fou contre les chemins
/// arbitraires dans `delete` (pas de `/`, `\`, `..`).
fn parse_id(id: &str) -> Option<u64> {
    let (ts, host) = id.split_once('-')?;
    if ts.is_empty() || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return None;
    }
    ts.parse().ok()
}

fn is_valid_id(id: &str) -> bool {
    parse_id(id).is_some()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const PASS: &str = "correct horse battery staple";

    fn store(dir: &TempDir, host: &str, retention: Retention) -> ShareStore {
        ShareStore::new(dir.path(), PASS, host, retention)
    }

    fn files(dir: &TempDir) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// Écrit directement une entrée avec un ts choisi (pour tester tri/purge
    /// sans dépendre de l'horloge).
    fn write_at(s: &ShareStore, ts: u64, text: &str) -> String {
        let id = format!("{ts}-{}", s.host);
        let plain = serde_json::to_vec(&StoredEntry {
            host: s.host.clone(),
            ts,
            text: text.into(),
        })
        .unwrap();
        fs::write(s.entry_path(&id), s.encrypt(&plain).unwrap()).unwrap();
        id
    }

    #[test]
    fn push_then_list_roundtrip() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "linux-box", Retention::default());
        let e = s.push("SELECT * FROM t; -- é ✓\nligne 2").unwrap();

        assert_eq!(e.host, "linux_box");
        assert_eq!(e.id, format!("{}-linux_box", e.ts));
        assert_eq!(files(&dir), vec![format!("{}.w2l", e.id)]);

        let r = s.list().unwrap();
        assert_eq!(r.unreadable, 0);
        assert_eq!(r.entries, vec![e]);
    }

    #[test]
    fn file_is_not_plaintext() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        let e = s.push("super-secret-token-123").unwrap();
        let raw = fs::read(s.entry_path(&e.id)).unwrap();
        assert!(raw.starts_with(MAGIC));
        let needle = b"super-secret";
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
        let needle = b"\"host\"";
        assert!(!raw.windows(needle.len()).any(|w| w == needle));
    }

    #[test]
    fn other_instance_same_passphrase_can_read() {
        // Deux postes = deux instances avec des salts différents.
        let dir = TempDir::new().unwrap();
        let linux = store(&dir, "linux", Retention::default());
        let windows = store(&dir, "WIN-PC", Retention::default());
        linux.push("depuis linux").unwrap();
        windows.push("depuis windows").unwrap();

        for s in [&linux, &windows] {
            let r = s.list().unwrap();
            assert_eq!(r.unreadable, 0);
            let mut texts: Vec<_> = r.entries.iter().map(|e| e.text.as_str()).collect();
            texts.sort();
            assert_eq!(texts, vec!["depuis linux", "depuis windows"]);
        }
    }

    #[test]
    fn wrong_passphrase_is_reported_not_fatal() {
        let dir = TempDir::new().unwrap();
        store(&dir, "a", Retention::default()).push("secret").unwrap();
        let bad = ShareStore::new(dir.path(), "wrong", "b", Retention::default());
        let r = bad.list().unwrap();
        assert!(r.entries.is_empty());
        assert_eq!(r.unreadable, 1);

        // Et ses propres entrées restent lisibles à côté.
        bad.push("mine").unwrap();
        let r = bad.list().unwrap();
        assert_eq!(r.entries.len(), 1);
        assert_eq!(r.entries[0].text, "mine");
        assert_eq!(r.unreadable, 1);
    }

    #[test]
    fn list_ignores_garbage_and_foreign_files() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        let good = s.push("ok").unwrap();
        fs::write(dir.path().join("123-h.w2l"), b"pas chiffre").unwrap();
        fs::write(dir.path().join("124-h.w2l"), b"").unwrap();
        fs::write(dir.path().join("notes.txt"), b"autre chose").unwrap();
        fs::write(dir.path().join("invalid-name!.w2l"), b"x").unwrap();
        fs::write(dir.path().join("125-h.tmp"), b"ecriture en cours").unwrap();
        fs::create_dir(dir.path().join("126-h.w2l")).unwrap();

        // Contenu valide mais ciphertext altéré.
        let id = write_at(&s, 127, "falsifie");
        let p = s.entry_path(&id);
        let mut raw = fs::read(&p).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        fs::write(&p, raw).unwrap();

        let r = s.list().unwrap();
        assert_eq!(r.entries, vec![good]);
        // 123, 124, 126 (dossier), 127 (altéré). Les noms invalides ne comptent pas.
        assert_eq!(r.unreadable, 4);
    }

    #[test]
    fn list_sorted_newest_first() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        write_at(&s, 2_000, "b");
        write_at(&s, 10_000, "c"); // plus de chiffres : le tri doit être numérique
        write_at(&s, 1_000, "a");
        let texts: Vec<_> = s.list().unwrap().entries.into_iter().map(|e| e.text).collect();
        assert_eq!(texts, vec!["c", "b", "a"]);
    }

    #[test]
    fn same_millisecond_push_does_not_overwrite() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        let ids: Vec<_> = (0..20).map(|i| s.push(&i.to_string()).unwrap().id).collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), 20);
        assert_eq!(s.list().unwrap().entries.len(), 20);
    }

    #[test]
    fn purge_max_entries_keeps_newest() {
        let dir = TempDir::new().unwrap();
        let s = store(
            &dir,
            "h",
            Retention {
                max_age: None,
                max_entries: Some(2),
            },
        );
        for ts in [1_000, 2_000, 3_000, 4_000] {
            write_at(&s, ts, &ts.to_string());
        }
        assert_eq!(s.purge_at(5_000).unwrap(), 2);
        let texts: Vec<_> = s.list().unwrap().entries.into_iter().map(|e| e.text).collect();
        assert_eq!(texts, vec!["4000", "3000"]);
    }

    #[test]
    fn purge_max_age() {
        let dir = TempDir::new().unwrap();
        let day = 86_400_000u64;
        let s = store(
            &dir,
            "h",
            Retention {
                max_age: Some(Duration::from_millis(7 * day)),
                max_entries: None,
            },
        );
        let now = 100 * day;
        write_at(&s, now - 8 * day, "vieux");
        write_at(&s, now - 6 * day, "recent");
        write_at(&s, now, "maintenant");
        assert_eq!(s.purge_at(now).unwrap(), 1);
        let texts: Vec<_> = s.list().unwrap().entries.into_iter().map(|e| e.text).collect();
        assert_eq!(texts, vec!["maintenant", "recent"]);
    }

    #[test]
    fn purge_also_removes_undecryptable_entries() {
        let dir = TempDir::new().unwrap();
        let other = ShareStore::new(dir.path(), "autre", "x", Retention::default());
        write_at(&other, 1_000, "illisible pour nous");
        let s = store(
            &dir,
            "h",
            Retention {
                max_age: None,
                max_entries: Some(0),
            },
        );
        assert_eq!(s.purge_at(2_000).unwrap(), 1);
        assert!(files(&dir).is_empty());
    }

    #[test]
    fn push_applies_retention() {
        let dir = TempDir::new().unwrap();
        let s = store(
            &dir,
            "h",
            Retention {
                max_age: None,
                max_entries: Some(3),
            },
        );
        for i in 0..5 {
            s.push(&format!("n{i}")).unwrap();
        }
        let texts: Vec<_> = s.list().unwrap().entries.into_iter().map(|e| e.text).collect();
        assert_eq!(texts, vec!["n4", "n3", "n2"]);
    }

    #[test]
    fn purge_keeps_fresh_tmp_files() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        fs::write(dir.path().join("1-h.tmp"), b"en cours").unwrap();
        s.purge().unwrap();
        assert_eq!(files(&dir), vec!["1-h.tmp"]);
    }

    #[test]
    fn delete_entry_and_idempotent() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        let a = s.push("a").unwrap();
        let b = s.push("b").unwrap();
        s.delete(&a.id).unwrap();
        s.delete(&a.id).unwrap(); // déjà supprimée : ok
        assert_eq!(s.list().unwrap().entries, vec![b]);
    }

    #[test]
    fn delete_rejects_path_traversal() {
        let dir = TempDir::new().unwrap();
        let s = store(&dir, "h", Retention::default());
        for id in ["../1-h", "1-h/../../etc", "1-..", "..", "", "1-", "-h", "1-h\\x", "abc-h"] {
            assert!(
                matches!(s.delete(id), Err(ShareError::InvalidId(_))),
                "id accepté : {id:?}"
            );
        }
    }

    #[test]
    fn unreachable_share() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("non-monte");
        let s = ShareStore::new(&missing, PASS, "h", Retention::default());
        assert!(matches!(s.list(), Err(ShareError::Unreachable(..))));
        assert!(matches!(s.push("x"), Err(ShareError::Unreachable(..))));
        assert!(matches!(s.delete("1-h"), Err(ShareError::Unreachable(..))));
        // Ne crée pas le dossier dans le dos de l'utilisateur (point de montage absent).
        assert!(!missing.exists());
    }

    #[test]
    fn sanitize_host_cases() {
        assert_eq!(sanitize_host("WIN-PC.local"), "WIN_PC_local");
        assert_eq!(sanitize_host(""), "unknown");
        assert_eq!(sanitize_host("../evil"), "___evil");
        assert_eq!(sanitize_host("été"), "_t_");
    }
}
