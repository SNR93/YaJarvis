//! Выборочный перенос состояния установленного плагина между колонками дома.
//! Права, источник пакета и включённость всегда остаются локальными.
use super::*;
use crate::secrets;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Read, Write},
};

type Rows = BTreeMap<String, Value>;
const MAX_DATA: usize = 2 * 1024 * 1024;
const MAX_STORE: usize = 256 * 1024;
const STANDARD_FILES: &[&str] = &[
    "account.json",
    "accounts.json",
    "auth.json",
    "cookies.txt",
    "cookies.json",
    "session.json",
    "token.json",
    "tokens.json",
    "settings.json",
    "config.json",
];

fn invalid() -> io::Error {
    io::Error::other("Не удалось синхронизировать данные плагина")
}

fn save_state(host: &Host, inner: &Inner) -> io::Result<()> {
    let value = serde_json::to_value(&inner.state).map_err(io::Error::other)?;
    secrets::write_encrypted(&host.data_dir, &host.state_path(), &value, false)
}

/// Секреты и связанное состояние имеют одну версию. Иначе независимое слияние
/// полей при входе на двух колонках может собрать сессию из разных аккаунтов.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    settings: Map<String, Value>,
    store: Map<String, Value>,
    files: BTreeMap<String, String>,
}

fn local_key(key: &str) -> bool {
    let name = key.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "device_id"
            | "deviceid"
            | "hardware_id"
            | "hardwareid"
            | "serial"
            | "serial_number"
            | "serialnumber"
            | "mac_address"
            | "macaddress"
            | "station_id"
            | "stationid"
            | "speaker_id"
            | "speakerid"
            | "cache"
            | "logs"
            | "log"
            | "tmp"
            | "downloads"
    ) || name.starts_with("cache_")
        || name.ends_with("_cache")
        || name.starts_with("cache:")
}

fn portable(m: &Manifest, s: &Setting) -> bool {
    !local_key(&s.key)
        && !matches!(
            s.options_source.as_str(),
            "wake_profiles" | "assistant_profiles"
        )
        && !m.realtime.as_ref().is_some_and(|c| c.owns(&s.key))
}

fn grouped(s: &Setting) -> bool {
    s.kind == "password"
        || secrets::is_secret_key(&s.key)
        || s.fields.iter().any(grouped)
        || ["login", "user", "email", "account", "session", "oauth"]
            .iter()
            .any(|name| s.key.to_ascii_lowercase().contains(name))
}

fn lua_store(m: &Manifest) -> bool {
    m.kind == "lua" && m.permissions.iter().any(|p| p == "storage")
}

fn safe_name(path: &str) -> bool {
    path.len() <= 180
        && path.split('/').all(|c| {
            !c.is_empty()
                && c.len() <= 80
                && !c.starts_with('.')
                && !c.ends_with('.')
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                && !local_key(c.split('.').next().unwrap_or_default())
        })
        && matches!(
            path.rsplit_once('.').map(|(_, ext)| ext),
            Some("json" | "txt" | "ini" | "cfg" | "conf" | "toml" | "session")
        )
}

pub(super) fn validate_files(m: &Manifest) -> Result<(), String> {
    if !m.sync_files.is_empty()
        && (m.kind != "rust"
            || m.sync_files.len() > 32
            || m.sync_files.iter().any(|p| !safe_name(p)))
    {
        return Err(
            "sync_files: укажите до 32 относительных путей к файлам данных Rust-плагина".into(),
        );
    }
    Ok(())
}

fn file_names(m: &Manifest) -> BTreeSet<String> {
    if m.kind != "rust" {
        return BTreeSet::new();
    }
    std::iter::once("data.json".into())
        .chain(
            STANDARD_FILES
                .iter()
                .copied()
                .chain(m.sync_files.iter().map(String::as_str))
                .map(|name| format!("data/{name}")),
        )
        .collect()
}

// Каждый компонент проверяется отдельно: в data/ могут оказаться ссылки
// на файл другой колонки, на исполняемый код или на секреты ядра.
fn checked(root: &Path, rel: &str) -> io::Result<PathBuf> {
    let mut path = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match path.symlink_metadata() {
            Ok(meta) if parts.peek().is_some() && meta.is_dir() => {}
            Ok(meta) if parts.peek().is_none() && meta.is_file() => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() != 1 || meta.mode() & 0o111 != 0 {
                        return Err(invalid());
                    }
                }
            }
            Ok(_) => return Err(invalid()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(path)
}

fn read(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(invalid());
    }
    let mut bytes = vec![];
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

fn read_store(dir: &Path, path: &Path) -> io::Result<Map<String, Value>> {
    let Some(bytes) = read(path, 2 * MAX_STORE)? else {
        return Ok(Map::new());
    };
    let mut data = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if secrets::has_encrypted(&data)
        && secrets::SecretBox::open_existing(dir)?
            .ok_or_else(invalid)?
            .decrypt_json(&mut data)
            != 0
    {
        return Err(invalid());
    }
    serde_json::from_value(data).map_err(|_| invalid())
}

fn store_path(dir: &Path, id: &str) -> io::Result<PathBuf> {
    checked(dir, &format!("plugins-data/{id}.json"))
}

fn file_path(dir: &Path, id: &str, name: &str) -> io::Result<PathBuf> {
    checked(dir, &format!("plugins/{id}/{name}"))
}

// Если в общем конфиге есть локальные поля, исключаем их из снимка.
// При восстановлении сохраняем соответствующие значения именно этой колонки.
fn json_parts(bytes: &[u8]) -> io::Result<(Value, Map<String, Value>)> {
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let mut local = Map::new();
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|key, item| {
            if local_key(key) {
                local.insert(key.clone(), item.clone());
                false
            } else {
                true
            }
        });
    }
    if secrets::has_encrypted(&value) {
        return Err(invalid());
    }
    Ok((value, local))
}

fn portable_file(name: &str, bytes: Vec<u8>) -> io::Result<Option<Vec<u8>>> {
    if !name.ends_with(".json") {
        return Ok(Some(bytes));
    }
    let (value, _) = json_parts(&bytes)?;
    if value.as_object().is_some_and(Map::is_empty) {
        return Ok(None);
    }
    Ok(Some(serde_json::to_vec(&value)?))
}

fn installed<'a>(inner: &'a Inner, id: &str, version: &str) -> io::Result<&'a Manifest> {
    let p = inner.plugins.get(id).ok_or_else(invalid)?;
    let m = &p.manifest;
    if !valid_id(id)
        || m.id != id
        || m.version != version
        || version.trim().is_empty()
        || version.eq_ignore_ascii_case("dev")
        || m.needs_newer_core()
        || p.err.starts_with("плагин повреждён")
        || inner.state.get(id).is_none_or(|s| s.removed)
    {
        return Err(invalid());
    }
    validate_files(m).map_err(|_| invalid())?;
    Ok(m)
}

fn capture(dir: &Path, m: &Manifest, settings: &Map<String, Value>) -> io::Result<Rows> {
    let mut rows = Rows::new();
    let mut account = Account::default();
    for field in m.settings.iter().filter(|s| portable(m, s)) {
        let Some(value) = settings.get(&field.key).filter(|v| !v.is_null()) else {
            continue;
        };
        if grouped(field) {
            account.settings.insert(field.key.clone(), value.clone());
        } else {
            rows.insert(format!("setting/{}", field.key), value.clone());
        }
    }
    if lua_store(m) {
        account.store = read_store(dir, &store_path(dir, &m.id)?)?;
        account.store.retain(|key, _| !local_key(key));
    }
    let mut remaining = MAX_DATA;
    for name in file_names(m) {
        if let Some(bytes) = read(&file_path(dir, &m.id, &name)?, remaining)? {
            remaining -= bytes.len();
            if let Some(bytes) = portable_file(&name, bytes)? {
                account.files.insert(name, STANDARD.encode(bytes));
            }
        }
    }
    if !account.settings.is_empty() || !account.store.is_empty() || !account.files.is_empty() {
        rows.insert("account".into(), serde_json::to_value(account)?);
    }
    if serde_json::to_vec(&rows)?.len() > MAX_DATA {
        return Err(invalid());
    }
    Ok(rows)
}

/// Подготавливаем содержимое только по перечню локального манифеста.
/// Ни один путь от удалённой колонки не используется в файловых операциях.
struct Update {
    settings: Map<String, Value>,
    files: BTreeMap<PathBuf, Option<Vec<u8>>>,
}

fn prepare(
    dir: &Path,
    m: &Manifest,
    local: &Map<String, Value>,
    rows: &Rows,
) -> io::Result<Update> {
    if rows.values().any(secrets::has_encrypted) || serde_json::to_vec(rows)?.len() > MAX_DATA {
        return Err(invalid());
    }
    let mut account: Account = match rows.get("account") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|_| invalid())?,
        None => Account::default(),
    };
    let mut settings = local.clone();
    let mut count = usize::from(rows.contains_key("account"));
    let mut effective = Map::new();
    for field in &m.settings {
        if let Some(default) = &field.default {
            effective.insert(field.key.clone(), default.clone());
        }
        if !portable(m, field) {
            continue;
        }
        let value = if grouped(field) {
            account.settings.remove(&field.key)
        } else {
            let item = rows.get(&format!("setting/{}", field.key));
            count += usize::from(item.is_some());
            item.cloned()
        };
        let Some(value) = value else {
            settings.remove(&field.key);
            continue;
        };
        if (field.kind == "password"
            && value
                .as_str()
                .is_none_or(|s| s.len() > MAX_TEXT_SETTING_BYTES))
            || (field.options_source == "time"
                && value.as_str().and_then(crate::settings::hhmm).is_none())
            || validate_setting_value(field, &value, 0).map_err(|_| invalid())? != value
        {
            return Err(invalid());
        }
        settings.insert(field.key.clone(), value);
    }
    if count != rows.len() || !account.settings.is_empty() {
        return Err(invalid());
    }
    effective.extend(settings.clone());
    for field in m.settings.iter().filter(|s| portable(m, s)) {
        validate_candidate(std::slice::from_ref(field), &effective).map_err(|_| invalid())?;
    }

    let mut files = BTreeMap::new();
    if lua_store(m) {
        if account
            .store
            .keys()
            .any(|k| k.is_empty() || k.len() > 256 || local_key(k))
        {
            return Err(invalid());
        }
        let path = store_path(dir, &m.id)?;
        let mut store = read_store(dir, &path)?;
        let old = store.clone();
        store.retain(|key, _| local_key(key));
        store.extend(account.store);
        if store != old {
            let mut value = Value::Object(store);
            if serde_json::to_vec(&value)?.len() > MAX_STORE {
                return Err(invalid());
            }
            secrets::encrypt_value(dir, &mut value)?;
            let bytes = serde_json::to_vec(&value)?;
            if bytes.len() > 2 * MAX_STORE {
                return Err(invalid());
            }
            files.insert(path, Some(bytes));
        }
    } else if !account.store.is_empty() {
        return Err(invalid());
    }
    for name in file_names(m) {
        let path = file_path(dir, &m.id, &name)?;
        let mut bytes = account
            .files
            .remove(&name)
            .map(|s| STANDARD.decode(s).map_err(|_| invalid()))
            .transpose()?;
        if name.ends_with(".json") {
            let mut value = if let Some(raw) = &bytes {
                let (data, extra) = json_parts(raw)?;
                if !extra.is_empty() || data.as_object().is_some_and(Map::is_empty) {
                    return Err(invalid());
                }
                data
            } else {
                json!({})
            };
            if let Some(old) = read(&path, MAX_DATA)? {
                let (previous, local) = json_parts(&old)?;
                if previous == value {
                    continue;
                }
                if !local.is_empty() {
                    value.as_object_mut().ok_or_else(invalid)?.extend(local);
                    bytes = Some(serde_json::to_vec(&value)?);
                }
            }
        }
        files.insert(path, bytes);
    }
    if !account.files.is_empty() {
        return Err(invalid());
    }
    Ok(Update { settings, files })
}

// Создаём новый файл с уникальным именем и закрытыми правами. Плагину
// доступна его папка data/, поэтому нельзя открыть готовый .tmp по ссылке.
fn replace(path: &Path, bytes: Option<&[u8]>) -> io::Result<()> {
    let Some(bytes) = bytes else {
        return fs::remove_file(path);
    };
    let parent = path.parent().ok_or_else(invalid)?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".sync-{}", crate::settings::rand_hex(8)));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

impl Host {
    pub(crate) fn sync_catalog(&self) -> BTreeMap<String, (String, String)> {
        let g = self.inner.lock().unwrap();
        g.plugins
            .iter()
            .filter_map(|(id, p)| {
                let m = installed(&g, id, &p.manifest.version).ok()?;
                Some((id.clone(), (m.name.clone(), m.version.clone())))
            })
            .collect()
    }

    pub(crate) fn sync_capture(&self, id: &str, version: &str) -> io::Result<Rows> {
        let _operation = self.install_lock.try_lock().map_err(|_| invalid())?;
        let g = self.inner.lock().unwrap();
        let m = installed(&g, id, version)?;
        let _store = STORE_LOCK.lock().unwrap();
        capture(&self.data_dir, m, &g.state[id].settings)
    }

    fn sync_commit(&self, id: &str, version: &str, before: &Rows, next: &Rows) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap();
        let m = installed(&g, id, version)?;
        let _store = STORE_LOCK.lock().unwrap();
        let local = &g.state[id].settings;
        if capture(&self.data_dir, m, local)? != *before {
            return Err(invalid());
        }
        let update = prepare(&self.data_dir, m, local, next)?;
        let mut undo = Vec::new();
        let result = (|| {
            for (path, new) in update.files {
                let old = read(&path, MAX_DATA)?;
                if old != new {
                    replace(&path, new.as_deref())?;
                    undo.push((path, old));
                }
            }
            if g.state[id].settings != update.settings {
                let old = std::mem::replace(&mut g.state_mut(id).settings, update.settings);
                if let Err(e) = save_state(self, &g) {
                    g.state_mut(id).settings = old;
                    return Err(e);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            for (path, old) in undo.into_iter().rev() {
                if replace(&path, old.as_deref()).is_err() {
                    log::error!("плагины: {id}: не удалось откатить перенос данных");
                }
            }
        }
        result
    }

    pub(crate) async fn sync_apply(
        self: &Arc<Self>,
        id: &str,
        version: &str,
        before: &Rows,
        next: &Rows,
    ) -> io::Result<()> {
        let host = self.clone();
        let (id, version, before, next) = (
            id.to_owned(),
            version.to_owned(),
            before.clone(),
            next.clone(),
        );
        // При таймауте сетевого запроса завершаем уже начатую операцию локально,
        // иначе колонка может остаться с остановленным плагином.
        tokio::spawn(async move {
            let _operation = host.install_lock.try_lock().map_err(|_| invalid())?;
            let running = {
                let g = host.inner.lock().unwrap();
                installed(&g, &id, &version)?;
                if before == next {
                    return Ok(());
                }
                g.plugins[&id].rt.as_ref().is_some_and(Runtime::running)
            };
            if running {
                host.stop(&id).await;
            }
            let commit = |before: Rows, next: Rows| {
                let (host, id, version) = (host.clone(), id.clone(), version.clone());
                tokio::task::spawn_blocking(move || host.sync_commit(&id, &version, &before, &next))
            };
            let result = commit(before.clone(), next.clone())
                .await
                .map_err(|_| invalid())
                .and_then(|v| v);
            if id == "yandex-music" {
                *host.yandex_accounts.lock().unwrap() = None;
            }
            if running {
                host.start(&id).await;
                if result.is_ok() && !host.running_ids().contains(&id) {
                    host.stop(&id).await;
                    let restored = commit(next, before).await;
                    host.start(&id).await;
                    restored.map_err(|_| invalid())??;
                    return Err(invalid());
                }
            }
            result
        })
        .await
        .map_err(|_| invalid())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(kind: &str) -> Arc<Host> {
        let dir =
            std::env::temp_dir().join(format!("jarvis-sync-{}", crate::settings::rand_hex(8)));
        let host = Host::new(dir.clone(), Hooks::default());
        let plugin_dir = host.dir().join("demo");
        fs::create_dir_all(plugin_dir.join("data")).unwrap();
        let mut manifest: Manifest = serde_json::from_value(json!({
            "id":"demo", "name":"Demo", "kind":kind, "version":"1.0", "permissions":["storage"],
            "settings":[{"key":"region","type":"text"},{"key":"api_token","type":"password"},
                        {"key":"device_id","type":"text"}]
        }))
        .unwrap();
        if kind == "rust" {
            manifest.sync_files.push("state/profile.json".into());
        }
        let mut g = host.inner.lock().unwrap();
        g.plugins.insert(
            "demo".into(),
            Plugin {
                manifest,
                dir: plugin_dir,
                rt: None,
                err: String::new(),
            },
        );
        g.state_mut("demo").enabled = false;
        drop(g);
        host
    }

    #[tokio::test]
    async fn lua_store_and_account_are_reencrypted_without_changing_permissions() {
        let a = fixture("lua");
        let b = fixture("lua");
        let token = crate::settings::rand_hex(10);
        a.set_settings(
            "demo",
            json!({"region":"ru","api_token":token,"device_id":"from"})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        b.set_settings("demo", json!({"device_id":"to"}).as_object().unwrap())
            .unwrap();
        let store = |h: &Host| store_path(&h.data_dir, "demo").unwrap();
        secrets::write_encrypted(
            &a.data_dir,
            &store(&a),
            &json!({"token":token,"cache":5}),
            true,
        )
        .unwrap();
        secrets::write_encrypted(&b.data_dir, &store(&b), &json!({"cache":4}), true).unwrap();
        let next = a.sync_capture("demo", "1.0").unwrap();
        assert_eq!(next.len(), 2);
        assert!(next.contains_key("account") && next.contains_key("setting/region"));
        let before = b.sync_capture("demo", "1.0").unwrap();
        assert!(before.is_empty());
        b.sync_apply("demo", "1.0", &before, &next).await.unwrap();
        assert!(b.sync_capture("demo", "1.0").unwrap() == next);
        assert_eq!(b.settings("demo")["device_id"], "to");
        assert_eq!(read_store(&b.data_dir, &store(&b)).unwrap()["cache"], 4);
        assert!(!b.inner.lock().unwrap().state["demo"].enabled);
        for path in [store(&b), b.state_path()] {
            assert!(!fs::read_to_string(path).unwrap().contains(&token));
        }
        b.sync_apply("demo", "1.0", &next, &before).await.unwrap();
        assert!(b.sync_capture("demo", "1.0").unwrap().is_empty());
        for h in [a, b] {
            fs::remove_dir_all(&h.data_dir).unwrap();
        }
    }

    #[tokio::test]
    async fn rust_files_are_allowed_locally_and_rolled_back_on_save_error() {
        let a = fixture("rust");
        let b = fixture("rust");
        let dir = |h: &Host| h.dir().join("demo/data");
        fs::create_dir_all(dir(&a).join("state")).unwrap();
        fs::write(
            dir(&a).join("state/profile.json"),
            br#"{"name":"demo","device_id":"from"}"#,
        )
        .unwrap();
        fs::write(dir(&b).join("config.json"), br#"{"device_id":"to"}"#).unwrap();
        fs::write(
            dir(&a).join("config.json"),
            br#"{"mode":"fast","device_id":"from"}"#,
        )
        .unwrap();
        fs::write(dir(&a).join("cookies.txt"), b"fixture").unwrap();
        fs::write(dir(&a).join("player.log"), b"log").unwrap();
        a.set_settings("demo", json!({"region":"ru"}).as_object().unwrap())
            .unwrap();
        assert_eq!(a.sync_catalog()["demo"].1, "1.0");
        assert!(a.sync_capture("demo", "1.1").is_err());
        let next = a.sync_capture("demo", "1.0").unwrap();
        let before = Rows::new();
        assert!(b.sync_apply("demo", "1.1", &before, &next).await.is_err());
        let mut bad = next.clone();
        bad.get_mut("account").unwrap()["files"]["../plugin.json"] = json!("e30=");
        assert!(b.sync_apply("demo", "1.0", &before, &bad).await.is_err());
        fs::create_dir(b.state_path()).unwrap();
        assert!(b.sync_apply("demo", "1.0", &before, &next).await.is_err());
        assert!(!dir(&b).join("cookies.txt").exists());
        assert!(b.sync_capture("demo", "1.0").unwrap().is_empty());
        fs::remove_dir(b.state_path()).unwrap();
        b.sync_apply("demo", "1.0", &before, &next).await.unwrap();
        assert!(
            b.sync_apply("demo", "1.0", &before, &next).await.is_err(),
            "повторное применение к устаревшей базе"
        );
        assert_eq!(fs::read(dir(&b).join("cookies.txt")).unwrap(), b"fixture");
        assert!(dir(&b).join("state/profile.json").exists());
        assert_eq!(
            fs::read(dir(&b).join("state/profile.json")).unwrap(),
            br#"{"name":"demo"}"#
        );
        assert!(b.sync_capture("demo", "1.0").unwrap() == next);
        assert!(!dir(&b).join("player.log").exists());
        b.sync_apply("demo", "1.0", &next, &before).await.unwrap();
        assert!(!dir(&b).join("cookies.txt").exists());
        assert_eq!(
            fs::read(dir(&b).join("config.json")).unwrap(),
            br#"{"device_id":"to"}"#
        );
        for h in [a, b] {
            fs::remove_dir_all(&h.data_dir).unwrap();
        }
    }

    #[test]
    fn manifest_rejects_unsafe_paths() {
        for name in [
            "../etc/passwd.txt",
            "/data/file.json",
            "state/./data.json",
            "x\\y.json",
            "cache/file.json",
            "main.lua",
            "plugin.so",
            "secrets.key",
        ] {
            let m = Manifest {
                kind: "rust".into(),
                sync_files: vec![name.into()],
                ..Default::default()
            };
            assert!(validate_files(&m).is_err(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_export_files_outside_data() {
        let h = fixture("rust");
        let dir = h.dir().join("demo/data");
        std::os::unix::fs::symlink(&h.data_dir, dir.join("state")).unwrap();
        assert!(h.sync_capture("demo", "1.0").is_err());
        fs::remove_dir_all(&h.data_dir).unwrap();
    }
}
