//! Общее ядро: пути, настройки, события, фоновые задачи, утилиты.
use once_cell::sync::{Lazy, OnceCell};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

pub use mccore::{Ctx, Res};

/// Передаёт настройки панели (прокси, ключ CurseForge) общей библиотеке.
pub fn sync_mccore() {
    mccore::configure(mccore::Config {
        proxy: set_str("proxy"),
        curseforge_key: set_str("curseforgeKey"),
        tmp_dir: DATA.join("tmp"),
        user_agent: concat!("mc-admin-panel/", env!("CARGO_PKG_VERSION")).into(),
    });
}
#[macro_export]
macro_rules! bail { ($($t:tt)*) => { return Err(format!($($t)*)) }; }

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
pub fn new_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = now_ms() * 64 + SEQ.fetch_add(1, Ordering::Relaxed) % 64;
    radix36(n)
}
fn radix36(mut n: u64) -> String {
    let d = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut s = Vec::new();
    loop { s.push(d[(n % 36) as usize]); n /= 36; if n == 0 { break; } }
    s.reverse();
    String::from_utf8(s).unwrap()
}

// ---------- пути ----------
// Данные панели — %APPDATA%\MC Admin Panel (совместимо с прежней Electron-версией),
// серверы и бэкапы по умолчанию — Документы\MC Servers.
/// Портативный режим: exe называется «…Portable.exe» (или рядом лежит файл `portable`).
/// Всё — данные, Java, серверы, бэкапы — хранится в папке «MC Admin Panel Data» рядом с exe.
pub static PORTABLE: Lazy<Option<PathBuf>> = Lazy::new(|| {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    let by_name = exe.file_stem()?.to_string_lossy().to_lowercase().contains("portable");
    (by_name || dir.join("portable").exists()).then(|| dir.join("MC Admin Panel Data"))
});
// MCPANEL_DATA позволяет запустить панель с отдельной папкой данных (тесты).
pub static DATA: Lazy<PathBuf> = Lazy::new(|| {
    let d = std::env::var_os("MCPANEL_DATA").map(PathBuf::from)
        .or_else(|| PORTABLE.as_ref().map(|p| p.join("data")))
        .unwrap_or_else(|| dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("MC Admin Panel"));
    let _ = std::fs::create_dir_all(&d);
    d
});
pub static HOME: Lazy<PathBuf> = Lazy::new(|| {
    if let Some(p) = PORTABLE.as_ref() { return p.clone(); }
    dirs::document_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")).join("MC Servers")
});

pub fn read_json(f: &Path) -> Option<Value> {
    std::fs::read_to_string(f).ok().and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
}
pub fn write_atomic(f: &Path, bytes: &[u8]) -> Res<()> {
    use std::io::Write;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = f.with_extension(format!("{}.{}.tmp", std::process::id(), seq));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).ctx("Создание временного файла")?;
    let result = out.write_all(bytes).and_then(|_| out.sync_all());
    drop(out);
    let result = result.and_then(|_| std::fs::rename(&tmp, f));
    if result.is_err() { let _ = std::fs::remove_file(&tmp); }
    result.ctx("Запись файла")
}

pub fn write_json<T: Serialize>(f: &Path, v: &T) -> Res<()> {
    if let Some(p) = f.parent() { std::fs::create_dir_all(p).ctx("")?; }
    write_atomic(f, &serde_json::to_vec_pretty(v).ctx("Кодирование JSON")?)?;
    let context = format!("Проверка JSON {}", f.display());
    let bytes = std::fs::read(f).ctx(&context)?;
    serde_json::from_slice::<Value>(&bytes).ctx(&context)?;
    Ok(())
}

// ---------- настройки ----------
fn defaults() -> Map<String, Value> {
    let mc = dirs::config_dir().unwrap_or_default().join(".minecraft");
    let v = json!({
        "serversDir": HOME.join("servers"),
        "backupsDir": HOME.join("backups"),
        "maxBackups": 5,
        "javaPath": "auto",
        "minecraftDir": mc,
        "defaultRamMb": 4096,
        "proxy": "auto",
        "launchAtLogin": false,
        "minimizeToTray": true,
        "notifications": true,
        "quickCommands": [],
        "webEnabled": false,
        "port": 7777,
        "webLan": false,
        "webPassword": "",
        "mobileEnabled": false,
        "curseforgeKey": "", "backupMirrorDir": "", "webdavUrl": "", "webdavUser": "", "webdavPass": "",
        "autoUpdateCheck": true,
    });
    v.as_object().unwrap().clone()
}
fn settings_file() -> PathBuf { DATA.join("settings.json") }
pub static SETTINGS: Lazy<RwLock<Map<String, Value>>> = Lazy::new(|| {
    let mut s = defaults();
    if let Some(Value::Object(saved)) = read_json(&settings_file()) {
        for (k, v) in saved { s.insert(k, v); }
    }
    // папки и параметры, выбранные в установщике
    if let Some(inst) = mccore::take_installer_settings(&DATA) {
        for (k, v) in inst { s.insert(k, v); }
        let _ = write_json(&settings_file(), &s);
    }
    RwLock::new(s)
});
pub fn settings() -> Value { Value::Object(SETTINGS.read().clone()) }
pub fn set_str(k: &str) -> String {
    match SETTINGS.read().get(k) { Some(Value::String(s)) => s.clone(), Some(v) if !v.is_null() => v.to_string(), _ => String::new() }
}
pub fn set_u64(k: &str) -> u64 {
    match SETTINGS.read().get(k) { Some(Value::Number(n)) => n.as_u64().unwrap_or(0), Some(Value::String(s)) => s.parse().unwrap_or(0), _ => 0 }
}
pub fn set_bool(k: &str) -> bool { SETTINGS.read().get(k).and_then(|v| v.as_bool()).unwrap_or(false) }

pub fn save_settings(patch: Value) -> Res<Value> {
    let Value::Object(p) = patch else { bail!("Неверные настройки") };
    let defs = defaults();
    {
        let mut s = SETTINGS.write();
        for (k, mut v) in p {
            // числа из полей ввода приходят строками — приводим к типу по умолчанию
            if let (Some(Value::Number(_)), Value::String(st)) = (defs.get(&k), &v) {
                v = st.trim().parse::<u64>().map(Value::from).unwrap_or(Value::from(0));
            }
            s.insert(k, v);
        }
        write_json(&settings_file(), &*s)?;
    }
    emit(json!({ "type": "settings" }));
    for f in SETTINGS_HOOKS.lock().iter() { f(); }
    Ok(settings())
}
pub static SETTINGS_HOOKS: Lazy<Mutex<Vec<Box<dyn Fn() + Send + Sync>>>> = Lazy::new(|| Mutex::new(Vec::new()));

// ---------- события для UI (Tauri + WebSocket веб-режима) ----------
pub static APP: OnceCell<tauri::AppHandle> = OnceCell::new();
pub static BUS: Lazy<broadcast::Sender<Arc<String>>> = Lazy::new(|| broadcast::channel(4096).0);
pub static LISTENERS: Lazy<Mutex<Vec<Box<dyn Fn(&Value) + Send + Sync>>>> = Lazy::new(|| Mutex::new(Vec::new()));

pub fn emit(msg: Value) {
    use tauri::Emitter;
    if let Some(app) = APP.get() { let _ = app.emit("msg", &msg); }
    if BUS.receiver_count() > 0 { let _ = BUS.send(Arc::new(msg.to_string())); }
    for l in LISTENERS.lock().iter() { l(&msg); }
}
pub fn on_event(f: impl Fn(&Value) + Send + Sync + 'static) { LISTENERS.lock().push(Box::new(f)); }

// ---------- фоновые задачи с прогрессом ----------
#[derive(Serialize, Clone)]
pub struct JobItem {
    pub key: String,
    pub title: String,
    pub detail: String,
    pub status: &'static str,
    pub progress: u32,
    pub request: Value,
    #[serde(rename = "changedFiles", skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
}

#[derive(Serialize, Clone)]
pub struct JobData { pub id: u64, pub title: String, pub progress: u32, pub status: &'static str, pub log: Vec<String>, pub started: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")] pub items: Vec<JobItem>,
    #[serde(skip_serializing_if = "Value::is_null")] pub target: Value,
    #[serde(skip_serializing_if = "Value::is_null")] pub result: Value,
    pub cancellable: bool,
    #[serde(rename = "cancelRequested")] pub cancel_requested: bool,
    #[serde(skip)] cancel: Arc<AtomicBool>,
}

pub static JOBS: Lazy<Mutex<BTreeMap<u64, JobData>>> = Lazy::new(|| Mutex::new(BTreeMap::new()));
static JOB_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct Job { pub id: u64, last: Arc<Mutex<Instant>>, cancel: Arc<AtomicBool> }

impl Job {
    pub fn new(title: impl Into<String>) -> Job {
        let id = JOB_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let d = JobData { id, title: title.into(), progress: 0, status: "running", log: vec![], started: now_ms(), items: vec![], target: Value::Null,
            result: Value::Null, cancellable: false, cancel_requested: false, cancel: cancel.clone() };
        {
            let mut j = JOBS.lock();
            j.insert(id, d);
            while j.len() > 30 {
                let Some(k) = j.iter().find(|(_, d)| d.status != "running").map(|(k, _)| *k) else { break };
                j.remove(&k);
            }
        }
        let job = Job { id, cancel, last: Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1))) };
        job.push();
        job
    }
    pub fn enable_cancel(&self) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) { d.cancellable = true; }
        self.push();
    }

    pub fn cancel(id: u64) -> Res<()> {
        let data = {
            let mut jobs = JOBS.lock();
            let d = jobs.get_mut(&id).ok_or("Задача не найдена")?;
            if !d.cancellable || d.status != "running" { bail!("Эту задачу уже нельзя отменить"); }
            d.cancel.store(true, Ordering::Release);
            d.cancel_requested = true;
            d.clone()
        };
        emit(json!({ "type": "job", "job": data }));
        Ok(())
    }

    pub fn is_cancelled(&self) -> bool { self.cancel.load(Ordering::Acquire) }

    /// Применение набора после этой точки выполняется до конца.
    pub fn begin_commit(&self) -> bool {
        {
            let mut jobs = JOBS.lock();
            if self.is_cancelled() { return false; }
            if let Some(d) = jobs.get_mut(&self.id) { d.cancellable = false; }
        }
        self.push();
        true
    }

    pub fn set_result(&self, result: Value) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) { d.result = result; }
    }

    pub fn cancelled(&self, message: &str) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) {
            d.status = "cancelled";
            d.cancellable = false;
            for item in &mut d.items {
                if !matches!(item.status, "done" | "error" | "skipped") {
                    item.status = "skipped";
                    item.detail = "Задача отменена".into();
                }
            }
            d.log.push(message.into());
        }
        self.push();
    }

    fn push(&self) {
        let d = JOBS.lock().get(&self.id).cloned();
        if let Some(d) = d { emit(json!({ "type": "job", "job": d })); }
    }
    pub fn step(&self, text: Option<&str>, progress: Option<f64>) {
        {
            let mut j = JOBS.lock();
            let Some(d) = j.get_mut(&self.id) else { return };
            if let Some(t) = text { d.log.push(t.to_string()); if d.log.len() > 200 { d.log.remove(0); } }
            if let Some(p) = progress { d.progress = p.clamp(0.0, 100.0).round() as u32; }
        }
        let mut last = self.last.lock();
        if text.is_some() || last.elapsed() > Duration::from_millis(400) { *last = Instant::now(); drop(last); self.push(); }
    }
    pub fn set_items(&self, target: Value, items: Vec<JobItem>) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) { d.target = target; d.items = items; }
        self.push();
    }
    pub fn item(&self, index: usize, status: &'static str, detail: &str, progress: u32) {
        if let Some(item) = JOBS.lock().get_mut(&self.id).and_then(|d| d.items.get_mut(index)) {
            item.status = status;
            item.detail = detail.into();
            item.progress = progress;
        }
        self.push_items();
    }
    pub fn item_conflicts(&self, index: usize, conflicts: Value) {
        if let Some(item) = JOBS.lock().get_mut(&self.id).and_then(|d| d.items.get_mut(index)) {
            item.request["conflicts"] = conflicts;
        }
    }

    pub fn item_result(&self, index: usize, status: &'static str, detail: &str, changed_files: Vec<String>, title: &str) {
        if let Some(data) = JOBS.lock().get_mut(&self.id) {
            if let Some(item) = data.items.get_mut(index) {
                item.status = status;
                item.progress = if status == "done" { 100 } else { 0 };
                item.detail = detail.into();
                item.changed_files = changed_files;
            }
            data.log.push(format!("{title}: {detail}"));
            if data.log.len() > 200 { data.log.remove(0); }
        }
        self.push_items();
    }
    fn push_items(&self) {
        let mut last = self.last.lock();
        if last.elapsed() >= Duration::from_millis(200) { *last = Instant::now(); drop(last); self.push(); }
    }
    pub fn log(&self, text: &str) { self.step(Some(text), None) }
    pub fn progress(&self, p: f64) { self.step(None, Some(p)) }
    pub fn done(&self, text: &str) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) { d.status = "done"; d.cancellable = false; d.progress = 100; d.log.push(text.into()); }
        self.push();
    }
    pub fn fail(&self, e: &str) {
        if let Some(d) = JOBS.lock().get_mut(&self.id) { d.status = "error"; d.cancellable = false; d.log.push(format!("Ошибка: {e}")); }
        self.push();
    }
    pub fn finish(&self, r: &Res<()>, ok: &str) { match r { Ok(_) => self.done(ok), Err(e) => self.fail(e) } }
}
pub fn jobs() -> Vec<JobData> { JOBS.lock().values().cloned().collect() }

// ---------- файловые утилиты ----------
pub fn safe_name(s: &str) -> String {
    let r: String = s.chars().map(|c| if c.is_alphanumeric() || " ._-".contains(c) { c } else { '_' }).collect();
    let r = r.trim().to_string();
    if r.is_empty() { "server".into() } else { r }
}
pub fn file_name(p: &str) -> String {
    Path::new(p).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}
pub fn dir_size(p: &Path) -> u64 {
    walkdir::WalkDir::new(p).into_iter().flatten().filter_map(|e| e.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()
}
pub fn ls(p: &Path) -> Vec<String> {
    std::fs::read_dir(p).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default()
}
/// Команда без всплывающего консольного окна.
pub fn command(prog: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut c = tokio::process::Command::new(prog);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}
pub fn open_path(p: &str) -> Res<()> {
    let path = PathBuf::from(p);
    if !path.exists() { std::fs::create_dir_all(&path).ctx("Папка не найдена")?; }
    tauri_plugin_opener::open_path(path, None::<&str>).ctx("Открытие папки")
}
pub fn arg_str(a: &Value, k: &str) -> String {
    match a.get(k) { Some(Value::String(s)) => s.clone(), Some(Value::Null) | None => String::new(), Some(v) => v.to_string() }
}
