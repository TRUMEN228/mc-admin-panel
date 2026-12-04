//! Резервные копии миров: zip с ротацией слотов, безопасный бэкап работающего сервера.
use crate::core::{self, emit, Ctx, Job, Res};
use crate::servers::{self, Server};
use crate::native;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub fn backup_dir(s: &Server) -> PathBuf {
    let base = if s.backup_dir.trim().is_empty() { core::set_str("backupsDir") } else { s.backup_dir.clone() };
    PathBuf::from(base).join(&s.name)
}
fn max_backups(s: &Server) -> usize { (if s.max_backups > 0 { s.max_backups as u64 } else { core::set_u64("maxBackups") }).max(1) as usize }

fn list_files(d: &Path) -> Vec<(String, u64, u64)> {
    let mut v: Vec<(String, u64, u64)> = std::fs::read_dir(d).map(|r| r.flatten().filter_map(|e| {
        let n = e.file_name().to_string_lossy().to_string();
        if !n.to_lowercase().ends_with(".zip") { return None; }
        let m = e.metadata().ok()?;
        let t = m.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
        Some((n, m.len(), t))
    }).collect()).unwrap_or_default();
    v.sort_by(|a, b| b.2.cmp(&a.2));
    v
}
pub fn list(id: &str) -> Res<Value> {
    let s = servers::get(id)?;
    let d = backup_dir(&s);
    let l: Vec<Value> = list_files(&d).into_iter().map(|(f, size, time)| json!({ "file": f, "size": size, "time": time })).collect();
    Ok(json!({ "dir": d, "list": l, "max": max_backups(&s) }))
}

fn world_dirs(s: &Server) -> Vec<String> {
    let props = servers::read_props(&s.id).unwrap_or(json!({}));
    let level = props["level-name"].as_str().filter(|x| !x.is_empty()).unwrap_or("world").to_string();
    std::fs::read_dir(&s.dir).map(|r| r.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| *n == level || n.starts_with(&format!("{level}_"))).collect()).unwrap_or_default()
}

struct BackupGuard(PathBuf);
static ACTIVE: parking_lot::Mutex<Vec<PathBuf>> = parking_lot::Mutex::new(Vec::new());
impl BackupGuard {
    fn reserve(s: &Server) -> Res<Self> {
        let dir = backup_dir(s);
        let mut active = ACTIVE.lock();
        if active.contains(&dir) { crate::bail!("Операция с бэкапом уже выполняется"); }
        active.push(dir.clone());
        Ok(Self(dir))
    }
}
impl Drop for BackupGuard {
    fn drop(&mut self) { ACTIVE.lock().retain(|dir| dir != &self.0); }
}

pub fn backup(id: &str, note: &str) -> Res<u64> {
    let s = servers::get(id)?;
    let guard = BackupGuard::reserve(&s)?;
    let server = servers::reserve_world(id, true)?;
    let job = Job::new(format!("Бэкап «{}»", s.name));
    let jid = job.id;
    let note = note.to_string();
    tauri::async_runtime::spawn(async move {
        let _guards = (guard, server);
        let id = s.id.clone();
        let running = servers::status(&id) == "running";
        let saved = if running {
            job.step(Some("Сохранение мира…"), Some(5.0));
            match servers::command(&id, "save-off").await {
                Ok(()) => servers::command_wait_log(&id, "save-all flush", r"(?i)Saved (the game|the world|all dimensions)|Игра сохранена|Мир сохран[её]н").await.map(|matched| {
                    if !matched { job.log("Подтверждение сохранения мира не получено за 3 с"); }
                }),
                Err(e) => Err(e),
            }
        } else { Ok(()) };
        let r = match saved {
            Ok(()) => {
                let j = job.clone();
                let s2 = s.clone();
                tauri::async_runtime::spawn_blocking(move || archive(&s2, &note, &j, true)).await.unwrap_or_else(|e| Err(e.to_string()))
            }
            Err(e) => Err(e),
        };
        if running && servers::is_running(&id) { let _ = servers::command(&id, "save-on").await; }
        if let Ok(f) = &r { offsite(&s, f, &job).await; }
        match &r {
            Ok(f) => job.done(&format!("Создан {f}")),
            Err(e) => { job.fail(e); native::notify("Ошибка бэкапа", &format!("«{}»: {e}", s.name)); }
        }
        emit(json!({ "type": "backups", "id": id }));
    });
    Ok(jid)
}

pub fn make_zip(s: &Server, note: &str, job: &Job) -> Res<String> {
    let _guard = BackupGuard::reserve(s)?;
    archive(s, note, job, true)
}

fn archive(s: &Server, note: &str, job: &Job, rotate: bool) -> Res<String> {
    let dirs = world_dirs(s);
    if dirs.is_empty() { crate::bail!("Папка мира не найдена (сервер ещё не запускался?)"); }
    let bdir = backup_dir(s);
    std::fs::create_dir_all(&bdir).ctx("Создание папки бэкапов")?;
    let ts = format!("{}-{}-{}", chrono::Local::now().format("%Y-%m-%d-%H-%M-%S-%3f"), std::process::id(), core::new_id());
    let name = if note.trim().is_empty() { format!("{ts}.zip") } else { format!("{ts}_{}.zip", core::safe_name(note)) };
    let path = bdir.join(&name);
    let tmp = path.with_extension("zip.tmp");
    let root = Path::new(&s.dir);
    let total: u64 = dirs.iter().map(|d| core::dir_size(&root.join(d))).sum::<u64>().max(1);
    let r = (|| -> Res<()> {
        let f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).ctx("Создание архива")?;
        let mut z = zip::ZipWriter::new(std::io::BufWriter::new(f));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).compression_level(Some(6)).large_file(true);
        let mut done = 0u64;
        let mut buf = vec![0u8; 256 * 1024];
        for d in &dirs {
            for entry in walkdir::WalkDir::new(root.join(d)) {
                let e = entry.ctx("Чтение папки мира")?;
                if e.file_type().is_symlink() { continue; }
                let rel = e.path().strip_prefix(root).ctx("Путь мира")?.to_string_lossy().replace('\\', "/");
                if e.file_type().is_dir() { z.add_directory(format!("{rel}/"), opts).ctx("Архив")?; continue; }
                if e.file_name() == "session.lock" { continue; }
                let mut src = std::fs::File::open(e.path()).ctx(&format!("Чтение {rel}"))?;
                z.start_file(rel, opts).ctx("Архив")?;
                loop {
                    let n = src.read(&mut buf).ctx("Чтение файла")?;
                    if n == 0 { break; }
                    z.write_all(&buf[..n]).ctx("Запись архива")?;
                    done += n as u64;
                }
                job.progress(10.0 + done as f64 / total as f64 * 88.0);
            }
        }
        let mut output = z.finish().ctx("Завершение архива")?;
        output.flush().ctx("Запись архива")?;
        output.get_ref().sync_all().ctx("Сохранение архива")?;
        drop(output);
        std::fs::rename(&tmp, &path).ctx("Публикация архива")
    })();
    if let Err(e) = r { let _ = std::fs::remove_file(&tmp); return Err(e); }
    if rotate {
        let mut kept = 1;
        for (old, _, _) in list_files(&bdir) {
            if old == name { continue; }
            if kept < max_backups(s) { kept += 1; continue; }
            if let Err(e) = std::fs::remove_file(bdir.join(&old)) { job.log(&format!("Ротация {old}: {e}")); }
        }
    }
    Ok(name)
}

fn extract_world_zip(arc: &Path, stage: &Path) -> Res<()> {
    let file = std::fs::File::open(arc).ctx("Открытие архива")?;
    let mut zip = zip::ZipArchive::new(file).ctx("Чтение архива")?;
    for i in 0..zip.len() {
        let entry = zip.by_index(i).ctx("Проверка записи архива")?;
        if entry.enclosed_name().is_none() || entry.is_symlink() {
            crate::bail!("Недопустимый путь в архиве: {}", entry.name());
        }
    }
    zip.extract(stage).ctx("Распаковка архива")
}

pub fn restore(id: &str, file: &str) -> Res<u64> {
    let s = servers::get(id)?;
    let server = servers::reserve_restore(id)?;
    let backup = BackupGuard::reserve(&s)?;
    let file = core::file_name(file);
    if !file.to_lowercase().ends_with(".zip") { crate::bail!("Выберите архив бэкапа"); }
    let job = Job::new(format!("Восстановление «{}» из {file}", s.name));
    let jid = job.id;
    tauri::async_runtime::spawn(async move {
        let _guards = (server, backup);
        let root = PathBuf::from(&s.dir);
        let stamp = core::new_id();
        let stage = root.join(format!(".world-restore-{stamp}.tmp"));
        let previous = root.join(format!(".world-old-{stamp}"));
        let arc = backup_dir(&s).join(&file);
        let r = async {
            tokio::fs::create_dir(&stage).await.ctx("Подготовка папки восстановления")?;
            job.step(Some("Распаковка и проверка архива…"), Some(10.0));
            let extract = stage.clone();
            tauri::async_runtime::spawn_blocking(move || extract_world_zip(&arc, &extract)).await.ctx("Распаковка")??;
            let level = servers::world_dir(&s);
            let name = level.file_name().and_then(|n| n.to_str()).ok_or("Неверное имя мира")?;
            if level.parent() != Some(root.as_path()) || !stage.join(name).join("level.dat").is_file() {
                crate::bail!("В архиве отсутствует level.dat для мира «{name}»");
            }
            let mut incoming = vec![];
            for entry in std::fs::read_dir(&stage).ctx("Чтение распакованного архива")? {
                let entry = entry.ctx("Чтение архива")?;
                let n = entry.file_name().to_string_lossy().into_owned();
                if (n == name || n.starts_with(&format!("{name}_"))) && entry.file_type().ctx("Проверка папки мира")?.is_dir() {
                    incoming.push(n);
                }
            }
            let current = world_dirs(&s);
            if !current.is_empty() {
                job.step(Some("Резервная копия текущего мира…"), Some(25.0));
                let (s2, j) = (s.clone(), job.clone());
                tauri::async_runtime::spawn_blocking(move || archive(&s2, "до-восстановления", &j, false)).await.ctx("Бэкап мира")??;
            }
            job.step(Some("Замена папок мира…"), Some(99.0));
            std::fs::create_dir(&previous).ctx("Подготовка папки отката")?;
            let mut moved = vec![];
            let mut installed = vec![];
            let replace = (|| -> Res<()> {
                for n in current {
                    std::fs::rename(root.join(&n), previous.join(&n)).ctx("Перемещение текущего мира")?;
                    moved.push(n);
                }
                for n in incoming {
                    if root.join(&n).exists() { crate::bail!("Путь «{n}» уже занят"); }
                    std::fs::rename(stage.join(&n), root.join(&n)).ctx("Установка мира")?;
                    installed.push(n);
                }
                Ok(())
            })();
            if let Err(e) = replace {
                let mut errors = vec![];
                for n in installed.into_iter().rev() {
                    if let Err(e) = std::fs::rename(root.join(&n), stage.join(&n)) { errors.push(format!("{n}: {e}")); }
                }
                for n in moved.into_iter().rev() {
                    if let Err(e) = std::fs::rename(previous.join(&n), root.join(&n)) { errors.push(format!("{n}: {e}")); }
                }
                if !errors.is_empty() { crate::bail!("{e}. Ошибка отката: {}. Исходные данные: {}", errors.join(", "), previous.display()); }
                return Err(e);
            }
            if let Err(e) = tokio::fs::remove_dir_all(&previous).await { job.log(&format!("Старая папка мира {}: {e}", previous.display())); }
            Ok(())
        }.await;
        let _ = tokio::fs::remove_dir_all(&stage).await;
        job.finish(&r, "Мир восстановлен");
        emit(json!({ "type": "backups", "id": s.id }));
    });
    Ok(jid)
}
pub fn delete(id: &str, file: &str) -> Res<()> {
    let s = servers::get(id)?;
    let _guard = BackupGuard::reserve(&s)?;
    std::fs::remove_file(backup_dir(&s).join(core::file_name(file))).ctx("Удаление")?;
    emit(json!({ "type": "backups", "id": id }));
    Ok(())
}

// ---------- копии бэкапов вне ПК: другой диск/папка облака и WebDAV ----------
/// После создания бэкапа: копия в папку (другой диск, Google Drive, OneDrive…) и загрузка по WebDAV (Яндекс Диск, Nextcloud…).
pub async fn offsite(s: &Server, file: &str, job: &Job) {
    let src = backup_dir(s).join(file);
    let mirror = core::set_str("backupMirrorDir");
    if !mirror.trim().is_empty() {
        let d = Path::new(mirror.trim()).join(core::safe_name(&s.name));
        let r = std::fs::create_dir_all(&d).and_then(|_| std::fs::copy(&src, d.join(file)).map(|_| ()));
        match r {
            Ok(()) => {
                let mut ex = list_files(&d);
                while ex.len() > max_backups(s) { let o = ex.pop().unwrap(); let _ = std::fs::remove_file(d.join(o.0)); }
                job.log(&format!("Копия сохранена: {}", d.display()));
            }
            Err(e) => { job.log(&format!("Не удалось скопировать в {}: {e}", d.display())); native::notify("Копия бэкапа не сохранена", &format!("«{}»: {e}", s.name)); }
        }
    }
    if !core::set_str("webdavUrl").trim().is_empty() {
        job.step(Some("Загрузка в облако…"), None);
        match webdav_put(&s.name, &src, file).await {
            Ok(()) => job.log("Загружено в облако (WebDAV)"),
            Err(e) => { job.log(&format!("Облако: {e}")); native::notify("Бэкап не загружен в облако", &format!("«{}»: {e}", s.name)); }
        }
    }
}
fn dav() -> (String, String, String) {
    (core::set_str("webdavUrl").trim().trim_end_matches('/').to_string(), core::set_str("webdavUser"), core::set_str("webdavPass"))
}
async fn dav_mkcol(url: &str, user: &str, pass: &str) -> Res<()> {
    let r = mccore::http::client().request(reqwest::Method::from_bytes(b"MKCOL").unwrap(), url).basic_auth(user, Some(pass)).send().await.map_err(|e| format!("Сеть: {e}"))?;
    match r.status().as_u16() { 200..=299 | 405 => Ok(()), 401 | 403 => Err("неверный логин или пароль".into()), c => Err(format!("сервер ответил {c}")) }
}
async fn webdav_put(server: &str, src: &Path, file: &str) -> Res<()> {
    use futures_util::StreamExt;
    let (base, user, pass) = dav();
    let root = format!("{base}/MCAdminPanel");
    let dir = format!("{root}/{}", urlencoding::encode(&core::safe_name(server)));
    dav_mkcol(&root, &user, &pass).await?;
    dav_mkcol(&dir, &user, &pass).await?;
    let f = tokio::fs::File::open(src).await.ctx("Чтение бэкапа")?;
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let stream = futures_util::stream::unfold(f, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 1 << 20];
        match f.read(&mut buf).await { Ok(0) => None, Ok(n) => { buf.truncate(n); Some((Ok::<_, std::io::Error>(buf), f)) } Err(e) => Some((Err(e), f)) }
    }).boxed();
    let r = mccore::http::client().put(format!("{dir}/{}", urlencoding::encode(file))).basic_auth(&user, Some(&pass))
        .header("Content-Length", len).body(reqwest::Body::wrap_stream(stream)).send().await.map_err(|e| format!("Сеть: {e}"))?;
    if r.status().is_success() { Ok(()) } else { Err(format!("сервер ответил {}", r.status().as_u16())) }
}
/// Проверка подключения к WebDAV из настроек.
pub async fn webdav_test() -> Res<Value> {
    let (base, user, pass) = dav();
    if base.is_empty() { crate::bail!("Укажите адрес WebDAV"); }
    dav_mkcol(&format!("{base}/MCAdminPanel"), &user, &pass).await?;
    Ok(json!({ "ok": true }))
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[test]
    fn corrupt_archive_is_rejected_before_switching_world() {
        let root = std::env::temp_dir().join(format!("mcpanel-restore-{}", core::new_id()));
        let world = root.join("world");
        std::fs::create_dir_all(&world).unwrap();
        std::fs::write(world.join("level.dat"), b"original").unwrap();
        let archive = root.join("bad.zip");
        std::fs::write(&archive, b"truncated zip").unwrap();

        assert!(extract_world_zip(&archive, &root.join("restore")).is_err());
        assert_eq!(std::fs::read(world.join("level.dat")).unwrap(), b"original");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
