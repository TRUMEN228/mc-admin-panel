//! Моды сервера, каталог Modrinth и наборы модов клиента.
use crate::core::{self, emit, Ctx, Res, DATA};
use crate::{http, installer, providers, servers};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const MR: &str = "https://api.modrinth.com/v2";
fn enc(v: &Value) -> String { urlencoding::encode(&v.to_string()).into_owned() }

// ---------- jar-файлы ----------
fn list_jars(dir: &Path) -> Vec<Value> {
    scan_jars(dir, false).unwrap_or_default()
}

fn scan_jars(dir: &Path, strict: bool) -> std::io::Result<Vec<Value>> {
    let mut files = vec![];
    for entry in std::fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if strict => return Err(e),
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        let enabled = lower.ends_with(".jar");
        if !enabled && !lower.ends_with(".jar.disabled") { continue; }
        files.push(json!({ "file": name, "enabled": enabled, "size": entry.metadata().map_or(0, |m| m.len()) }));
    }
    files.sort_by_key(|file| str_field(file, "file").to_ascii_lowercase());
    Ok(files)
}

fn toggle(dir: &Path, file: &str) -> Res<()> {
    let _guard = UpdateGuard::reserve(dir)?;
    let f = core::file_name(file);
    let to = match f.strip_suffix(".disabled") { Some(b) => b.to_string(), None => format!("{f}.disabled") };
    std::fs::rename(dir.join(&f), dir.join(to)).ctx("Переименование")
}
fn copy_in(dir: &Path, paths: &[String]) -> Res<Vec<String>> {
    let _guard = UpdateGuard::reserve(dir)?;
    std::fs::create_dir_all(dir).ctx("")?;
    let mut out = vec![];
    for p in paths {
        let n = core::file_name(p);
        if !n.to_lowercase().ends_with(".jar") { continue; }
        std::fs::copy(p, dir.join(&n)).ctx(&format!("Копирование {n}"))?;
        out.push(n);
    }
    if out.is_empty() { crate::bail!("Нет .jar-файлов"); }
    Ok(out)
}
fn write_upload(dir: &Path, name: &str, b64: &str) -> Res<()> {
    let _guard = UpdateGuard::reserve(dir)?;
    use base64::Engine;
    let n = core::file_name(name);
    if !n.to_lowercase().ends_with(".jar") { crate::bail!("Можно загружать только .jar"); }
    std::fs::create_dir_all(dir).ctx("")?;
    let data = base64::engine::general_purpose::STANDARD.decode(b64).ctx("Неверные данные")?;
    std::fs::write(dir.join(n), data).ctx("Запись файла")
}

// ---------- моды сервера ----------
pub fn mods_dir(s: &servers::Server) -> PathBuf { Path::new(&s.dir).join(if s.loader == "paper" { "plugins" } else { "mods" }) }
pub fn server_mods(id: &str) -> Res<Value> { let s = servers::get(id)?; let d = mods_dir(&s); Ok(json!({ "dir": d, "list": list_jars(&d) })) }
pub fn toggle_server_mod(id: &str, f: &str) -> Res<()> { toggle(&mods_dir(&servers::get(id)?), f) }
pub fn delete_server_mod(id: &str, f: &str) -> Res<()> {
    let dir = mods_dir(&servers::get(id)?);
    let _guard = UpdateGuard::reserve(&dir)?;
    std::fs::remove_file(dir.join(core::file_name(f))).ctx("Удаление")
}
pub fn add_server_files(id: &str, paths: &[String]) -> Res<Vec<String>> { copy_in(&mods_dir(&servers::get(id)?), paths) }
pub fn upload_server_file(id: &str, name: &str, b64: &str) -> Res<()> { write_upload(&mods_dir(&servers::get(id)?), name, b64) }
pub async fn install_server_mod(id: &str, provider: &str, pid: &str) -> Res<Vec<String>> {
    let s = servers::get(id)?;
    let d = mods_dir(&s);
    let _guard = UpdateGuard::reserve(&d)?;
    tokio::fs::create_dir_all(&d).await.ctx("")?;
    providers::install(provider, pid, &s.mc_version, &s.loader, &d).await
}

// ---------- наборы модов клиента ----------
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ModSet {
    pub id: String,
    pub name: String,
    #[serde(default)] pub mc_version: String,
    #[serde(default)] pub loader: String,
    #[serde(default)] pub loader_version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub builtin: bool,
    /// у импортированных наборов — внешняя папка mods (файлы остаются на месте)
    #[serde(default, skip_serializing_if = "Option::is_none")] pub dir: Option<String>,
    #[serde(flatten)] pub extra: Map<String, Value>,
}
fn sets_file() -> PathBuf { DATA.join("clientsets.json") }
static SETS: Lazy<Mutex<Vec<ModSet>>> = Lazy::new(|| {
    let v = core::read_json(&sets_file()).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_else(|| vec![ModSet {
        id: "vanilla".into(), name: "Ванильный Minecraft".into(), mc_version: String::new(), loader: "vanilla".into(),
        loader_version: String::new(), builtin: true, dir: None, extra: Map::new(),
    }]);
    Mutex::new(v)
});
fn save_sets() { let l = SETS.lock().clone(); let _ = core::write_json(&sets_file(), &l); }
fn get_set(id: &str) -> Res<ModSet> { SETS.lock().iter().find(|s| s.id == id).cloned().ok_or("Набор не найден".into()) }
pub fn set_dir(id: &str) -> PathBuf {
    SETS.lock().iter().find(|s| s.id == id).and_then(|s| s.dir.clone()).map(PathBuf::from).unwrap_or_else(|| DATA.join("clientsets").join(id))
}
pub fn raw_sets() -> Vec<ModSet> { SETS.lock().clone() }
pub fn add_set(mut s: ModSet) -> ModSet { s.id = core::new_id(); SETS.lock().push(s.clone()); save_sets(); s }
pub fn list_sets() -> Value {
    json!(raw_sets().into_iter().map(|s| { let mods = list_jars(&set_dir(&s.id)); let mut v = serde_json::to_value(&s).unwrap(); v["mods"] = json!(mods); v }).collect::<Vec<_>>())
}
pub fn create_set(o: &Value) -> Res<ModSet> {
    let name = match core::arg_str(o, "name") { n if n.trim().is_empty() => "Новый набор".to_string(), n => n.trim().to_string() };
    let s = ModSet { id: core::new_id(), name, mc_version: core::arg_str(o, "mcVersion"), loader: match core::arg_str(o, "loader") { l if l.is_empty() => "fabric".into(), l => l },
        loader_version: core::arg_str(o, "loaderVersion"), builtin: false, dir: None, extra: Map::new() };
    SETS.lock().push(s.clone());
    save_sets();
    std::fs::create_dir_all(set_dir(&s.id)).ctx("")?;
    Ok(s)
}
pub fn update_set(id: &str, p: &Value) -> Res<Value> {
    let mut l = SETS.lock();
    let s = l.iter_mut().find(|s| s.id == id).ok_or("Набор не найден")?;
    if s.builtin { crate::bail!("Встроенный набор нельзя изменить"); }
    for (k, f) in [("name", &mut s.name), ("mcVersion", &mut s.mc_version), ("loader", &mut s.loader), ("loaderVersion", &mut s.loader_version)] {
        if let Some(v) = p.get(k).and_then(|v| v.as_str()) { *f = v.trim().to_string(); }
    }
    let v = serde_json::to_value(&*s).unwrap();
    drop(l);
    save_sets();
    Ok(v)
}
pub fn delete_set(id: &str) -> Res<()> {
    let s = get_set(id)?;
    if s.builtin { crate::bail!("Нельзя удалить встроенный набор"); }
    let dir = set_dir(id);
    let _guard = UpdateGuard::reserve(&dir)?;
    SETS.lock().retain(|x| x.id != id);
    save_sets();
    if s.dir.is_none() { let _ = std::fs::remove_dir_all(dir); }
    Ok(())
}
pub async fn install_set_mod(id: &str, provider: &str, pid: &str) -> Res<Vec<String>> {
    let s = get_set(id)?;
    if s.mc_version.is_empty() { crate::bail!("Сначала укажите версию Minecraft набора"); }
    let dir = set_dir(id);
    let _guard = UpdateGuard::reserve(&dir)?;
    providers::install(provider, pid, &s.mc_version, &s.loader, &dir).await
}
pub fn delete_set_mod(id: &str, f: &str) -> Res<()> {
    let dir = set_dir(id);
    let _guard = UpdateGuard::reserve(&dir)?;
    std::fs::remove_file(dir.join(core::file_name(f))).ctx("Удаление")
}
pub fn toggle_set_mod(id: &str, f: &str) -> Res<()> { toggle(&set_dir(id), f) }
pub fn add_set_files(id: &str, paths: &[String]) -> Res<Vec<String>> { copy_in(&set_dir(id), paths) }
pub fn upload_set_file(id: &str, name: &str, b64: &str) -> Res<()> { write_upload(&set_dir(id), name, b64) }

/// Набор из модов сервера: копирует всё, кроме модов, помеченных на Modrinth как «только сервер».
pub async fn set_from_server(sid: &str) -> Res<Value> {
    let srv = servers::get(sid)?;
    let src = mods_dir(&srv);
    let set = create_set(&json!({ "name": format!("{} (клиент)", srv.name), "mcVersion": srv.mc_version, "loader": srv.loader, "loaderVersion": srv.loader_version }))?;
    let jars: Vec<String> = list_jars(&src).into_iter().filter(|m| m["enabled"] == true).filter_map(|m| m["file"].as_str().map(String::from)).collect();
    let mut server_only = HashSet::new();
    let r: Res<()> = async {
        let hashes: HashMap<String, String> = jars.iter().filter_map(|f| std::fs::read(src.join(f)).ok().map(|b| (sha1_smol::Sha1::from(b).digest().to_string(), f.clone()))).collect();
        let r = http::post_json(&format!("{MR}/version_files"), &json!({ "hashes": hashes.keys().collect::<Vec<_>>(), "algorithm": "sha1" })).await?;
        let mut by_project = HashMap::new();
        if let Value::Object(m) = r { for (h, v) in m { if let (Some(p), Some(f)) = (v["project_id"].as_str(), hashes.get(&h)) { by_project.insert(p.to_string(), f.clone()); } } }
        if by_project.is_empty() { return Ok(()); }
        let ids: Vec<&String> = by_project.keys().collect();
        let projects = http::get_json(&format!("{MR}/projects?ids={}", enc(&json!(ids)))).await?;
        for p in projects.as_array().cloned().unwrap_or_default() {
            if p["client_side"] == "unsupported" { if let Some(f) = p["id"].as_str().and_then(|i| by_project.get(i)) { server_only.insert(f.clone()); } }
        }
        Ok(())
    }.await;
    let _ = r;
    let dst = set_dir(&set.id);
    for f in &jars { if !server_only.contains(f) { let _ = std::fs::copy(src.join(f), dst.join(f)); } }
    Ok(json!({ "set": set, "skipped": server_only.into_iter().collect::<Vec<_>>() }))
}

/// Применяет набор через временную папку рядом с действующей mods.
pub fn apply_set(id: &str, keep_backup: bool) -> Res<Value> {
    let set = get_set(id)?;
    let mc = PathBuf::from(core::set_str("minecraftDir"));
    let src = set_dir(id);
    let source_guard = UpdateGuard::reserve(&src)?;
    let target_guard = if src.canonicalize().ok() == mc.join("mods").canonicalize().ok() && src.is_dir() {
        None
    } else { Some(UpdateGuard::reserve(&mc.join("mods"))?) };
    let job = core::Job::new(format!("Применение набора «{}»", set.name));
    let jid = job.id;
    job.enable_cancel();
    tauri::async_runtime::spawn(async move {
        let _guards = (source_guard, target_guard);
        let mut files = vec![];
        let result = async {
            let mut stage = mccore::mods_dir::Stage::new(&mc)?;
            if set.loader != "vanilla" { files = scan_jars(&src, true).ctx(&format!("Чтение набора {}", src.display()))?; }
            let items = files.iter().enumerate().map(|(i, file)| core::JobItem {
                key: i.to_string(), title: str_field(file, "file").into(), detail: String::new(),
                status: "wait", progress: 0, request: Value::Null, changed_files: vec![],
            }).collect();
            job.set_items(json!({ "kind": "applySet" }), items);
            let mut kept = vec![false; files.len()];
            let mut disabled = 0;
            let mut duplicates = 0;
            let mut warnings = vec![];
            for (i, file) in files.iter().enumerate() {
                if job.is_cancelled() { return Ok::<_, String>(None); }
                let name = str_field(file, "file");
                if file["enabled"] != true {
                    disabled += 1;
                    job.item(i, "skipped", "Выключен в наборе", 0);
                    continue;
                }
                job.item(i, "copy", &format!("Копирование {} из {}", i + 1, files.len()), 0);
                let copy = async {
                    let path = stage.path(name, i)?;
                    stage.copy(&src.join(name), &path).await?;
                    stage.verify(name, i, file["size"].as_u64())
                }.await;
                let duplicate = match copy {
                    Ok(duplicate) => duplicate,
                    Err(e) => { job.item(i, "error", &e, 0); return Err(e); }
                };
                kept[i] = true;
                job.item(i, "verify", "Готов к применению", 100);
                if let Some(duplicate) = duplicate {
                    duplicates += 1;
                    kept[duplicate.skipped] = false;
                    let message = format!("Дубликат «{}»: оставлен «{}»", str_field(&files[duplicate.skipped], "file"), duplicate.kept);
                    job.item(duplicate.skipped, "skipped", &message, 0);
                    warnings.push(message);
                }
                job.progress(90.0 * (i + 1) as f64 / files.len() as f64);
            }
            if !job.begin_commit() { return Ok(None); }
            let report = stage.publish(".mcpanel-set", &set.name, keep_backup, |line| job.log(line))?;
            drop(stage);
            let copied = kept.iter().filter(|v| **v).count();
            for (i, kept) in kept.into_iter().enumerate() {
                if kept { job.item(i, "done", "Скопирован", 100); }
            }
            warnings.extend(report.warnings);
            job.step(Some("Профиль загрузчика…"), Some(95.0));
            let note = if set.loader == "vanilla" { "Моды отключены. Запустите обычную версию Minecraft.".into() }
                else { install_client_loader(&set, &mc).await.unwrap_or_else(|e| format!("Загрузчик не установлен: {e}")) };
            let backup = report.backup.as_ref().map(|p| p.display().to_string());
            let backup_text = backup.as_deref().map_or_else(|| "копия не сохранена".into(), |p| format!("прежняя папка: {p}"));
            let message = format!("Скопировано {copied} · выключено {disabled} · дубликатов {duplicates} · {backup_text}. {note}");
            Ok(Some((message, json!({ "backup": backup, "copied": copied, "disabled": disabled, "duplicates": duplicates, "warnings": warnings }))))
        }.await;
        match result {
            Ok(Some((message, data))) => { job.set_result(data); job.done(&message); }
            Ok(None) => job.cancelled("Применение набора отменено. Действующая папка mods сохранена."),
            Err(e) => job.fail(&e),
        }
    });
    Ok(json!({ "job": jid }))
}

/// Установка загрузчика в клиент: Fabric — профиль напрямую, Forge/NeoForge — открывается официальный установщик.
async fn install_client_loader(s: &ModSet, mc: &Path) -> Res<String> {
    if s.loader_version.is_empty() { return Ok("Версия загрузчика не указана — профиль лаунчера не создан.".into()); }
    match s.loader.as_str() {
        "fabric" => {
            let prof = http::get_json(&format!("https://meta.fabricmc.net/v2/versions/loader/{}/{}/profile/json", s.mc_version, s.loader_version)).await?;
            let pid = prof["id"].as_str().ok_or("Неверный профиль")?.to_string();
            core::write_json(&mc.join("versions").join(&pid).join(format!("{pid}.json")), &prof)?;
            let lpf = mc.join("launcher_profiles.json");
            let mut lp = core::read_json(&lpf).unwrap_or(json!({ "profiles": {} }));
            let now = chrono::Utc::now().to_rfc3339();
            lp["profiles"][format!("mcpanel-{}", s.id)] = json!({ "name": format!("MC Panel: {}", s.name), "type": "custom", "lastVersionId": pid, "icon": "Furnace", "created": now, "lastUsed": now });
            core::write_json(&lpf, &lp)?;
            Ok(format!("Профиль «MC Panel: {}» добавлен в лаунчер.", s.name))
        }
        l @ ("forge" | "neoforge") => {
            let url = installer::loader_installer_url(l, &s.mc_version, &s.loader_version);
            let f = DATA.join("tmp").join(core::file_name(&url));
            http::download(&url, &f, |_| {}).await?;
            let major = installer::mc_version_info(&s.mc_version).await.ok().and_then(|i| i["javaVersion"]["majorVersion"].as_u64()).unwrap_or(17) as u32;
            let java = installer::ensure_java(major, None).await?;
            // javaw — без консольного окна, установщик Forge показывает собственный GUI
            let javaw = java.with_file_name(if cfg!(windows) { "javaw.exe" } else { "java" });
            let mut args = http::java_proxy_args();
            args.extend(["-jar".into(), f.to_string_lossy().to_string()]);
            std::process::Command::new(if javaw.exists() { javaw } else { java }).args(args).current_dir(f.parent().unwrap()).spawn().ctx("Запуск установщика")?;
            Ok(format!("Открыт установщик {l} — выберите «Install client»."))
        }
        _ => Ok(String::new()),
    }
}

// ---------- обновления ----------
fn target(kind: &str, id: &str) -> Res<(PathBuf, String, String)> {
    if kind == "mods" { let s = servers::get(id)?; Ok((mods_dir(&s), s.mc_version, s.loader)) }
    else { let s = get_set(id)?; Ok((set_dir(id), s.mc_version, s.loader)) }
}
pub async fn check_updates(kind: &str, id: &str) -> Res<Value> {
    let (d, mc, l) = target(kind, id)?;
    if mc.is_empty() { crate::bail!("Не указана версия Minecraft"); }
    let _guard = UpdateGuard::reserve(&d)?;
    let mut report = providers::check_updates(&d, &mc, &l).await?;
    report["dir"] = json!(d);
    let unknown = report["unknown"].as_array().cloned().unwrap_or_default();
    if let Some(updates) = report["updates"].as_array_mut() {
        for update in updates {
            let from = str_field(update, "file");
            if from.to_ascii_lowercase().ends_with(".disabled") { continue; }
            let meta = mccore::modmeta::read_jar(&d.join(from));
            let Some(id) = meta["id"].as_str() else { continue };
            let new = str_field(update, "newFile");
            let conflicts = unknown.iter().filter_map(Value::as_str).filter_map(|file| {
                if !file.to_ascii_lowercase().ends_with(".jar") { return None; }
                let path = d.join(file);
                if mccore::modmeta::read_jar(&path)["id"].as_str()? != id { return None; }
                let sha1 = mccore::sha1_hex(&std::fs::read(path).ok()?);
                Some(LocalConflict { file: file.into(), replaces: new.into(), sha1 })
            }).collect::<Vec<_>>();
            update["conflicts"] = json!(conflicts);
        }
    }
    Ok(report)
}
struct UpdateGuard(PathBuf);
static UPDATING: Lazy<Mutex<HashSet<PathBuf>>> = Lazy::new(|| Mutex::new(HashSet::new()));
impl UpdateGuard {
    fn reserve(dir: &Path) -> Res<Self> {
        let path = dir.canonicalize().ok().or_else(|| {
            Some(dir.parent()?.canonicalize().ok()?.join(dir.file_name()?))
        }).unwrap_or_else(|| dir.to_owned());
        if !UPDATING.lock().insert(path.clone()) { crate::bail!("Папка модов занята другой операцией"); }
        Ok(Self(path))
    }
}
impl Drop for UpdateGuard {
    fn drop(&mut self) { UPDATING.lock().remove(&self.0); }
}

struct SourceJar { filename: String, sha1: String }

struct Replacement {
    old: Option<SourceJar>,
    name: String,
    staged: PathBuf,
    sha1: String,
}

struct UpdatePlan {
    files: Vec<Replacement>,
    graph: Vec<providers::Artifact>,
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str { v[key].as_str().unwrap_or("") }

struct UpdateCatalog<'a> {
    installed: &'a [providers::InstalledMod],
    mc: &'a str,
    loader: &'a str,
    selected: &'a HashMap<(String, String), String>,
}

async fn stage_update(u: &Value, catalog: &UpdateCatalog<'_>, stage: &Path, job: &core::Job, index: usize) -> Res<UpdatePlan> {
    let UpdateCatalog { installed, mc, loader, selected } = *catalog;
    let (provider, project, version) = (str_field(u, "provider"), str_field(u, "project"), str_field(u, "versionId"));
    let filename = str_field(u, "file");
    let existing = if filename.is_empty() { None } else {
        Some(installed.iter().find(|m| m.filename == filename && m.provider == provider && m.project == project
            && m.sha1 == str_field(u, "sha1")).ok_or("Исходный jar изменился или занят. Остановите Minecraft/сервер и проверьте обновления заново")?)
    };
    let disabled = existing.is_some_and(|m| m.filename.to_ascii_lowercase().ends_with(".disabled"));
    let label = format!("{} → {}", str_field(u, "current"), str_field(u, "latest"));
    job.item(index, "deps", &format!("{label} · зависимости"), 0);
    let graph = providers::update_graph(provider, project, version, mc, loader, installed, selected).await?;
    let mut files = vec![];
    for (i, file) in graph.iter().enumerate() {
        let matches: Vec<_> = installed.iter().filter(|m| m.provider == provider && m.project == file.project).collect();
        if matches.len() > 1 {
            let names = matches.iter().map(|m| m.filename.as_str()).collect::<Vec<_>>().join(", ");
            crate::bail!("У проекта {} уже несколько JAR: {names}. Устраните дубликаты", file.project);
        }
        let old = if i == 0 { existing.or_else(|| matches.first().copied()) } else { matches.first().copied() };
        if let Some(m) = old {
            if m.filename.to_ascii_lowercase().ends_with(".disabled") && !(i == 0 && disabled) {
                let title = u["title"].as_str().filter(|t| !t.is_empty()).or_else(|| u["file"].as_str()).unwrap_or(project);
                crate::bail!("Обязательная зависимость {} выключена. Включите её вручную, она нужна для «{title}»", m.filename);
            }
            if m.version == file.version { continue; }
        }
        let name = if i == 0 && disabled { format!("{}.disabled", file.name) } else { file.name.clone() };
        if files.iter().any(|r: &Replacement| r.name.eq_ignore_ascii_case(&name)) { crate::bail!("Совпадение имени jar: {name}"); }
        let staged = stage.join(format!("{i}.jar"));
        let detail = format!("{label} · {}", file.name);
        job.item(index, "download", &detail, 0);
        let sha1 = providers::download_artifact(file, &staged, |p| job.item(index, "download", &detail, (p * 100.0) as u32),
            || job.item(index, "verify", &detail, 100)).await?;
        let old = old.map(|m| SourceJar { filename: m.filename.clone(), sha1: m.sha1.clone() });
        files.push(Replacement { old, name, staged, sha1 });
    }
    Ok(UpdatePlan { files, graph })
}

#[derive(Serialize)]
struct LocalConflict { file: String, replaces: String, sha1: String }

fn staged_conflicts(dir: &Path, files: &[Replacement], known: &[providers::InstalledMod]) -> Res<Vec<LocalConflict>> {
    let artifacts: Vec<_> = files.iter().filter(|file| file.name.to_ascii_lowercase().ends_with(".jar")).filter_map(|file| {
        let id = mccore::modmeta::read_jar(&file.staged)["id"].as_str()?.to_owned();
        Some((file, id))
    }).collect();
    let mut conflicts = vec![];
    for file in list_jars(dir).iter().filter(|f| f["enabled"] == true) {
        let name = str_field(file, "file");
        if known.iter().any(|m| m.filename.eq_ignore_ascii_case(name)) { continue; }
        let path = dir.join(name);
        let meta = mccore::modmeta::read_jar(&path);
        let Some(id) = meta["id"].as_str() else { continue };
        if let Some((new, _)) = artifacts.iter().find(|(_, id2)| id == id2) {
            let sha1 = mccore::sha1_hex(&std::fs::read(&path).ctx(&format!("Проверка локального JAR «{name}»"))?);
            if name.eq_ignore_ascii_case(&new.name) && sha1 == new.sha1 { continue; }
            conflicts.push(LocalConflict { file: name.into(), replaces: new.name.clone(), sha1 });
        }
    }
    Ok(conflicts)
}

#[derive(Default)]
struct ConflictChanges { disabled: Vec<Replacement>, retired: Vec<SourceJar>, messages: Vec<String> }

fn prepare_conflict_changes(dir: &Path, stage: &Path, conflicts: &[LocalConflict], request: &Value) -> Res<ConflictChanges> {
    let mut changes = ConflictChanges::default();
    for (i, conflict) in conflicts.iter().enumerate() {
        let action = request["conflictActions"].as_array().into_iter().flatten().find(|action| {
            action["file"] == conflict.file && action["sha1"] == conflict.sha1
        });
        let old = SourceJar { filename: conflict.file.clone(), sha1: conflict.sha1.clone() };
        match action.and_then(|a| a["action"].as_str()) {
            Some("disable") => {
                let staged = stage.join(format!("conflict-{i}.jar"));
                std::fs::copy(dir.join(&conflict.file), &staged).ctx("Подготовка отключения локального JAR")?;
                verify_source(stage, &SourceJar { filename: format!("conflict-{i}.jar"), sha1: conflict.sha1.clone() })?;
                let name = format!("{}.disabled", conflict.file);
                changes.disabled.push(Replacement { old: Some(old), name, staged, sha1: conflict.sha1.clone() });
                changes.messages.push(format!("Отключён «{}»", conflict.file));
            }
            Some("remove") => {
                changes.retired.push(old);
                changes.messages.push(format!("Убран из mods «{}», копия сохранена", conflict.file));
            }
            _ => crate::bail!("Конфликт: «{}» ↔ «{}». Выберите действие для локального JAR", conflict.file, conflict.replaces),
        }
    }
    Ok(changes)
}

fn verify_source(dir: &Path, old: &SourceJar) -> Res<()> {
    let bytes = std::fs::read(dir.join(&old.filename)).ctx("Исходный JAR изменился или недоступен")?;
    if mccore::sha1_hex(&bytes) != old.sha1 { crate::bail!("Файл «{}» изменился во время подготовки", old.filename); }
    Ok(())
}

fn publish_update<'a>(dir: &Path, backup: &Path, files: impl IntoIterator<Item = &'a Replacement>, retired: &[SourceJar]) -> Res<Vec<String>> {
    std::fs::create_dir_all(backup).ctx("Папка резервных копий jar")?;
    let files: Vec<_> = files.into_iter().collect();
    let removed: HashSet<_> = files.iter().filter_map(|f| f.old.as_ref()).chain(retired)
        .map(|old| old.filename.to_ascii_lowercase()).collect();
    let mut needed = vec![];
    let mut destinations = HashSet::new();
    for f in files {
        if !destinations.insert(f.name.to_ascii_lowercase()) { crate::bail!("Совпадение имени JAR: {}", f.name); }
        let dest = dir.join(&f.name);
        let already = dest.is_file() && mccore::sha1_hex(&std::fs::read(&dest).ctx("Чтение текущего jar")?) == f.sha1;
        if already && f.old.as_ref().map_or(true, |old| old.filename.eq_ignore_ascii_case(&f.name) || !dir.join(&old.filename).exists()) {
            continue;
        }
        if dest.exists() && !removed.contains(&f.name.to_ascii_lowercase()) {
            crate::bail!("Файл «{}» уже существует", f.name);
        }
        if let Some(old) = &f.old { verify_source(dir, old)?; }
        needed.push(f);
    }
    for old in retired { verify_source(dir, old)?; }
    let mut moved = vec![];
    let mut installed = vec![];
    let result = (|| -> Res<()> {
        for old in needed.iter().filter_map(|f| f.old.as_ref()).chain(retired) {
            let source = dir.join(&old.filename);
            let saved = backup.join(&old.filename);
            std::fs::rename(&source, &saved).ctx(&format!("Не удалось заменить «{}». Закройте Minecraft или остановите сервер", old.filename))?;
            moved.push((source, saved));
        }
        for f in needed {
            let dest = dir.join(&f.name);
            if dest.exists() { crate::bail!("Файл «{}» уже существует", f.name); }
            std::fs::rename(&f.staged, &dest).ctx("Установка проверенного jar")?;
            installed.push(dest);
        }
        Ok(())
    })();
    if let Err(e) = result {
        let mut errors = vec![];
        for p in installed.into_iter().rev() {
            if let Err(e) = std::fs::remove_file(&p) { errors.push(format!("{}: {e}", p.display())); }
        }
        for (old, saved) in moved.into_iter().rev() {
            if old.exists() { errors.push(format!("{}: путь занят", old.display())); }
            else if let Err(e) = std::fs::rename(saved, &old) { errors.push(format!("{}: {e}", old.display())); }
        }
        if !errors.is_empty() { crate::bail!("{e}. Ошибка отката: {}. Резервные копии: {}", errors.join(", "), backup.display()); }
        return Err(e);
    }
    Ok(installed.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect())
}

pub async fn check_deps(kind: &str, id: &str) -> Res<Value> {
    let (dir, mc, loader) = target(kind, id)?;
    let _guard = UpdateGuard::reserve(&dir)?;
    let installed = providers::installed_mods(&dir).await?;
    Ok(json!(providers::missing_dependencies(&installed, &mc, &loader)))
}

pub fn apply_updates(kind: &str, id: &str, list: &Value) -> Res<Value> {
    if kind != "mods" && kind != "sets" { crate::bail!("Неверный тип папки модов"); }
    let (dir, mc, loader) = target(kind, id)?;
    if mc.is_empty() { crate::bail!("Не указана версия Minecraft"); }
    let list = list.as_array().filter(|l| !l.is_empty()).ok_or("Выберите моды для обновления")?.clone();
    std::fs::create_dir_all(&dir).ctx("Создание папки модов")?;
    let guard = UpdateGuard::reserve(&dir)?;
    let job = core::Job::new("Обновление модов");
    job.enable_cancel();
    let jid = job.id;
    let items = list.iter().enumerate().map(|(i, u)| core::JobItem {
        key: i.to_string(), title: u["title"].as_str().or_else(|| u["file"].as_str()).unwrap_or("Мод").into(),
        detail: format!("{} → {}", str_field(u, "current"), str_field(u, "latest")),
        status: "wait", progress: 0, request: u.clone(), changed_files: vec![],
    }).collect();
    job.set_items(json!({ "kind": kind, "id": id }), items);
    tauri::async_runtime::spawn(async move {
        let stamp = core::new_id();
        let stage = dir.join(".update-tmp").join(&stamp);
        let backups = dir.join(".update-backup").join(&stamp);
        let total = list.len();
        let mut ok = 0;
        let mut failed = 0;
        let mut conflict_report = vec![];
        let prepared = async {
            let installed = providers::installed_mods(&dir).await?;
            let mut manifest = vec![];
            for jar in list_jars(&dir) {
                let file = str_field(&jar, "file");
                let info = installed.iter().find(|m| m.filename == file);
                let sha1 = if let Some(info) = info { Some(info.sha1.clone()) } else {
                    std::fs::read(dir.join(file)).ok().map(|bytes| mccore::sha1_hex(&bytes))
                };
                manifest.push(json!({ "file": file, "sha1": sha1, "project": info.map(|m| &m.project),
                    "provider": info.map(|m| m.provider), "version": info.map(|m| &m.version) }));
            }
            core::write_json(&dir.join(format!(".mcpanel-update-{stamp}.json")), &manifest)?;
            let selected: HashMap<_, _> = list.iter().filter_map(|u| {
                let (provider, project, version) = (str_field(u, "provider"), str_field(u, "project"), str_field(u, "versionId"));
                if project.is_empty() || version.is_empty() { return None; }
                Some(((provider.to_owned(), project.to_owned()), version.to_owned()))
            }).collect();
            let catalog = UpdateCatalog { installed: &installed, mc: &mc, loader: &loader, selected: &selected };
            let mut plans = vec![];
            for (i, u) in list.iter().enumerate() {
                if job.is_cancelled() { break; }
                plans.push(stage_update(u, &catalog, &stage.join(i.to_string()), &job, i).await);
                job.progress(50.0 * (i + 1) as f64 / total as f64);
            }
            Ok::<_, String>((plans, installed))
        }.await;
        match prepared {
            Ok((plans, installed)) => {
                let selected: HashMap<_, _> = list.iter().zip(&plans).filter_map(|(u, plan)| {
                    let root = plan.as_ref().ok()?.graph.first()?;
                    Some(((str_field(u, "provider"), root.project.as_str()), root.version.as_str()))
                }).collect();
                let mut published = HashMap::new();
                for (i, plan) in plans.iter().enumerate() {
                    if job.is_cancelled() { break; }
                    let result = plan.as_ref().map_err(Clone::clone).and_then(|p| {
                        let provider = str_field(&list[i], "provider");
                        for file in &p.graph {
                            let key = (provider, file.project.as_str());
                            if selected.get(&key).or_else(|| published.get(&key)).is_some_and(|v| *v != file.version) {
                                crate::bail!("Конфликт версий обязательной зависимости {}", file.project);
                            }
                        }
                        let conflicts = staged_conflicts(&dir, &p.files, &installed)?;
                        job.item_conflicts(i, json!(conflicts));
                        let changes = prepare_conflict_changes(&dir, &stage.join(i.to_string()), &conflicts, &list[i]).inspect_err(|e| conflict_report.push(e.clone()))?;
                        let mut changed = publish_update(&dir, &backups.join(i.to_string()), p.files.iter().chain(&changes.disabled), &changes.retired)?;
                        changed.extend(conflicts.into_iter().map(|old| old.file));
                        conflict_report.extend(changes.messages.iter().cloned());
                        for f in &p.graph { published.insert((provider, f.project.as_str()), f.version.as_str()); }
                        Ok((changed, changes.messages))
                    });
                    let label = list[i]["title"].as_str().or_else(|| list[i]["file"].as_str()).unwrap_or("Мод");
                    match result {
                        Ok((files, messages)) => {
                            ok += 1;
                            let detail = if files.is_empty() { "Актуальная версия уже установлена".to_owned() } else {
                                let (old, new) = (str_field(&list[i], "current"), str_field(&list[i], "latest"));
                                if old.is_empty() || new.is_empty() { files.join(", ") } else { format!("{old} → {new}") }
                            };
                            let detail = std::iter::once(detail).chain(messages).collect::<Vec<_>>().join(" · ");
                            job.item_result(i, "done", &detail, files, label);
                        }
                        Err(e) => {
                            failed += 1;
                            job.item_result(i, "error", &e, vec![], label);
                        }
                    }
                    job.progress(50.0 + 49.0 * (i + 1) as f64 / total as f64);
                }
            }
            Err(e) if !job.is_cancelled() => {
                failed = total;
                for i in 0..total { job.item(i, "error", &e, 0); }
                job.log(&e);
            }
            Err(_) => {}
        }
        let _ = tokio::fs::remove_dir_all(&stage).await;
        drop(guard);
        let summary = format!("Готово {ok} из {total} · ошибок {failed}");
        job.set_result(json!({ "conflicts": conflict_report }));
        let with_conflicts = |message: String| std::iter::once(message).chain(conflict_report.iter().cloned()).collect::<Vec<_>>().join("\n");
        if !job.begin_commit() {
            job.cancelled(&with_conflicts(format!("Обновление отменено, применено {ok} из {total} · ошибок {failed}")));
        } else if failed == 0 { job.done(&with_conflicts(summary)); } else { job.fail(&with_conflicts(summary)); }
    });
    Ok(json!({ "job": jid }))
}

pub async fn repair_deps(kind: &str, id: &str) -> Res<Value> {
    let issues = check_deps(kind, id).await?;
    let mut seen = HashSet::new();
    let requests = issues.as_array().into_iter().flatten().filter_map(|issue| {
        let key = (str_field(issue, "provider"), str_field(issue, "requires"), str_field(issue, "versionId"));
        seen.insert(key).then(|| json!({ "title": key.1, "provider": key.0, "project": key.1, "versionId": key.2 }))
    }).collect::<Vec<_>>();
    apply_updates(kind, id, &json!(requests))
}

// ---------- сборки .mrpack (например, от MC Mod Collector) ----------
/// Новый набор клиента из сборки: только моды для клиента.
pub fn import_pack_as_set(path: &str) -> Res<Value> {
    let p = crate::modpack::read(std::path::Path::new(path))?;
    let set = create_set(&json!({ "name": p.name, "mcVersion": p.mc, "loader": p.loader, "loaderVersion": p.loader_version }))?;
    let job = crate::core::Job::new(format!("Набор «{}» из сборки", p.name));
    let (jid, sid) = (job.id, set.id.clone());
    tauri::async_runtime::spawn(async move {
        let dir = set_dir(&sid);
        let r = crate::modpack::install_files(&p, "client", &dir, true, &|t, pr| job.step(t, pr), 0.0, 90.0).await;
        // локальные .jar из overrides/mods
        let r = match r {
            Ok(n) => {
                let tmp = DATA.join("tmp").join(format!("ov-{sid}"));
                let _ = crate::modpack::extract_overrides(&p, &tmp, false).await;
                let mut extra = 0;
                for f in core::ls(&tmp.join("mods")) { if std::fs::copy(tmp.join("mods").join(&f), dir.join(&f)).is_ok() { extra += 1; } }
                let _ = std::fs::remove_dir_all(&tmp);
                Ok(format!("Модов в наборе: {}", n + extra))
            }
            Err(e) => Err(e),
        };
        match &r { Ok(m) => job.done(m), Err(e) => job.fail(e) }
        emit(json!({ "type": "sets" }));
    });
    Ok(json!({ "set": set, "job": jid }))
}

/// Установка сборки на существующий сервер: серверные моды и настройки.
pub fn install_pack_to_server(id: &str, path: &str) -> Res<Value> {
    let s = servers::get(id)?;
    if servers::is_running(id) { crate::bail!("Сначала остановите сервер"); }
    let p = crate::modpack::read(std::path::Path::new(path))?;
    if p.loader != s.loader { crate::bail!("Сборка для {}, а сервер на {} — создайте новый сервер из этой сборки", installer::loader_title(&p.loader), installer::loader_title(&s.loader)); }
    if p.mc != s.mc_version { crate::bail!("Сборка для Minecraft {}, а сервер на {} — смените версию сервера или создайте новый из сборки", p.mc, s.mc_version); }
    let job = crate::core::Job::new(format!("Сборка «{}» → «{}»", p.name, s.name));
    let jid = job.id;
    tauri::async_runtime::spawn(async move {
        let dir = PathBuf::from(&s.dir);
        let r: Res<()> = async {
            let n = crate::modpack::install_files(&p, "server", &dir, false, &|t, pr| job.step(t, pr), 0.0, 92.0).await?;
            let o = crate::modpack::extract_overrides(&p, &dir, true).await?;
            job.step(Some(&format!("Файлов: {n}, настроек: {o}")), Some(99.0));
            Ok(())
        }.await;
        job.finish(&r, "Сборка установлена — запустите сервер");
    });
    Ok(json!({ "job": jid }))
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn jar_replacement_rolls_back_after_partial_publish() {
        let root = std::env::temp_dir().join(format!("mcpanel-update-{}", core::new_id()));
        std::fs::create_dir(&root).unwrap();
        let jar = root.join("mod.jar");
        let staged = root.join("staged");
        let backup = root.join("backup");
        std::fs::write(&jar, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        let update = Replacement {
            old: Some(SourceJar { filename: "mod.jar".into(), sha1: mccore::sha1_hex(b"old") }),
            name: "mod.jar".into(), staged: staged.clone(), sha1: mccore::sha1_hex(b"new"),
        };
        let missing = Replacement { old: None, name: "dep.jar".into(), staged: root.join("absent"), sha1: String::new() };
        assert!(publish_update(&root, &backup, &[update, missing], &[]).is_err());
        assert_eq!(std::fs::read(&jar).unwrap(), b"old");
        assert!(!root.join("dep.jar").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn a_local_conflict_needs_consent_and_can_be_disabled() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("mcpanel-conflict-{}", core::new_id()));
        let mods = root.join("mods");
        let stage = root.join("stage");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::create_dir(&stage).unwrap();
        let local = mods.join("manual.jar");
        let replacement = stage.join("incoming.jar");
        for (path, version) in [(&local, "1.0"), (&replacement, "2.0")] {
            let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
            jar.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default()).unwrap();
            write!(jar, "{}", json!({ "id": "testmod", "version": version })).unwrap();
            jar.finish().unwrap();
        }
        let bytes = std::fs::read(&local).unwrap();
        let file = Replacement { old: None, name: "updated.jar".into(), staged: replacement.clone(),
            sha1: mccore::sha1_hex(&std::fs::read(replacement).unwrap()) };
        let files = [file];
        let conflicts = staged_conflicts(&mods, &files, &[]).unwrap();
        assert_eq!(conflicts.len(), 1);
        assert!(prepare_conflict_changes(&mods, &stage, &conflicts, &json!({})).is_err());
        assert_eq!(std::fs::read(&local).unwrap(), bytes);
        let changes = prepare_conflict_changes(&mods, &stage, &conflicts, &json!({
            "conflictActions": [{ "file": "manual.jar", "sha1": conflicts[0].sha1, "action": "disable" }]
        })).unwrap();
        publish_update(&mods, &root.join("backup"), files.iter().chain(&changes.disabled), &changes.retired).unwrap();
        assert!(mods.join("updated.jar").exists());
        assert!(!local.exists());
        assert_eq!(std::fs::read(mods.join("manual.jar.disabled")).unwrap(), bytes);
        assert_eq!(std::fs::read(root.join("backup/manual.jar")).unwrap(), bytes);
        std::fs::remove_dir_all(&root).unwrap();
    }

}
