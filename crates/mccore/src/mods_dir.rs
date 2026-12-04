//! Подготовка и публикация папки модов клиента.
use crate::{Ctx, Res};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const BACKUP_LIMIT: usize = 3;

pub struct Stage {
    root: PathBuf,
    work: PathBuf,
    seen: BTreeMap<String, Candidate>,
}

struct Candidate { file: String, version: String, index: usize }

pub struct Duplicate { pub skipped: usize, pub kept: String }

pub struct ReplaceReport { pub backup: Option<PathBuf>, pub warnings: Vec<String> }

impl Stage {
    pub fn new(root: &Path) -> Res<Self> {
        if root.as_os_str().is_empty() || !root.is_dir() {
            crate::bail!("Укажите существующую папку Minecraft в настройках");
        }
        let root = root.canonicalize().ctx("Папка Minecraft")?;
        check_game_closed(&root)?;
        let work = root.join("mods.new");
        fs::create_dir(&work).map_err(|e| if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("Установка уже выполняется или осталась временная папка {}", work.display())
        } else { io_error("Подготовка папки Minecraft", e) })?;
        let stage = Self { root, work, seen: BTreeMap::new() };
        fs::create_dir(stage.files()).ctx("Подготовка файлов mods")?;
        Ok(stage)
    }

    fn files(&self) -> PathBuf { self.work.join("files") }

    pub fn path(&self, name: &str, index: usize) -> Res<PathBuf> {
        validate_name(name)?;
        let path = self.work.join(format!("candidate-{index}.jar"));
        if path.exists() { crate::bail!("Файл «{name}» уже подготовлен"); }
        Ok(path)
    }

    pub async fn copy(&self, src: &Path, dest: &Path) -> Res<()> {
        let expected = tokio::fs::metadata(src).await.map_err(|e| io_error(&format!("Чтение {}", src.display()), e))?.len();
        let copied = tokio::fs::copy(src, dest).await.map_err(|e| io_error(&format!("Копирование {}", src.display()), e))?;
        let actual = tokio::fs::metadata(dest).await.ctx("Проверка скопированного файла")?.len();
        if copied != expected || actual != expected { crate::bail!("Файл изменился во время копирования: {}", src.display()); }
        Ok(())
    }

    /// Проверяет архив и оставляет одну версию обнаруженного мода.
    pub fn verify(&mut self, file: &str, index: usize, size: Option<u64>) -> Res<Option<Duplicate>> {
        validate_name(file)?;
        let path = self.work.join(format!("candidate-{index}.jar"));
        let dest = self.files().join(file);
        let input = fs::File::open(&path).ctx(&format!("Проверка {file}"))?;
        if size.filter(|n| *n > 0).is_some_and(|n| input.metadata().map_or(true, |md| md.len() != n)) {
            crate::bail!("Размер файла «{file}» не соответствует сборке");
        }
        if zip::ZipArchive::new(input).ctx(&format!("Повреждённый архив {file}"))?.is_empty() {
            crate::bail!("Пустой архив «{file}»");
        }
        let meta = crate::modmeta::read_jar(&path);
        let id = meta["id"].as_str();
        let version = meta["version"].as_str().unwrap_or("").to_owned();
        let old = id.and_then(|id| self.seen.get(id));
        if let Some(old) = old {
            if version_order(&version, &old.version) != Ordering::Greater {
                fs::remove_file(&path).ctx("Удаление дубликата из временной папки")?;
                return Ok(Some(Duplicate { skipped: index, kept: old.file.clone() }));
            }
        }
        if dest.exists() && !old.is_some_and(|old| old.file.eq_ignore_ascii_case(file)) {
            crate::bail!("В наборе разные моды с одним именем файла «{file}»");
        }
        let duplicate = if let Some(old) = old {
            fs::remove_file(self.files().join(&old.file)).ctx("Удаление дубликата из временной папки")?;
            Some(Duplicate { skipped: old.index, kept: file.into() })
        } else { None };
        fs::rename(&path, &dest).ctx(&format!("Подготовка проверенного файла «{file}»"))?;
        if let Some(id) = id { self.seen.insert(id.into(), Candidate { file: file.into(), version, index }); }
        Ok(duplicate)
    }

    pub fn publish(&self, marker: &str, title: &str, keep_backup: bool, log: impl Fn(&str)) -> Res<ReplaceReport> {
        if !matches!(marker, ".mcpanel-set" | ".mccollector-pack") { crate::bail!("Недопустимое имя маркера"); }
        fs::write(self.files().join(marker), title).ctx("Запись маркера набора")?;
        check_game_closed(&self.root)?;
        self.publish_prepared(keep_backup, log)
    }

    fn publish_prepared(&self, keep_backup: bool, log: impl Fn(&str)) -> Res<ReplaceReport> {
        let mods = self.root.join("mods");
        let mut backup = None;
        match fs::symlink_metadata(&mods) {
            Ok(md) if md.is_dir() && !is_link(&md) => {
                let path = next_backup(&self.root)?;
                fs::rename(&mods, &path).map_err(|e| io_error(&format!("Сохранение прежней папки в {}", path.display()), e))?;
                backup = Some(path);
            }
            Ok(_) => crate::bail!("Путь {} занят файлом или ссылкой", mods.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("Проверка папки mods", e)),
        }
        if let Err(e) = fs::rename(self.files(), &mods) {
            let error = io_error("Публикация папки mods", e);
            if let Some(saved) = &backup {
                if mods.exists() { crate::bail!("{error}. Путь mods занят. Прежняя папка: {}", saved.display()); }
                if let Err(e) = fs::rename(saved, &mods) {
                    crate::bail!("{error}. Ошибка отката: {e}. Прежняя папка: {}", saved.display());
                }
            }
            return Err(error);
        }

        let mut warnings = vec![];
        if let Some(saved) = backup.as_ref().filter(|_| !keep_backup) {
            match fs::remove_dir_all(saved) {
                Ok(()) => backup = None,
                Err(e) => warnings.push(format!("Не удалось удалить прежнюю папку {}: {e}", saved.display())),
            }
        }
        rotate(&self.root, backup.as_deref(), log, &mut warnings);
        Ok(ReplaceReport { backup, warnings })
    }
}
impl Drop for Stage {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.work); }
}

fn is_link(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Точка повторной обработки включает ссылки и соединения каталогов.
        md.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    md.file_type().is_symlink()
}

fn next_backup(root: &Path) -> Res<PathBuf> {
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let prefix = format!("mods_backup_{stamp}");
    let mut last = None;
    for entry in fs::read_dir(root).ctx("Чтение папки резервных копий")? {
        let entry = entry.ctx("Чтение имени резервной копии")?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(suffix) = name.strip_prefix(&prefix) else { continue };
        let number = if suffix.is_empty() { Some(0) }
            else { suffix.strip_prefix('_').filter(|s| s.len() == 3).and_then(|s| s.parse::<u32>().ok()) };
        if let Some(number) = number { last = Some(last.map_or(number, |old: u32| old.max(number))); }
    }
    match last {
        None => Ok(root.join(prefix)),
        Some(n) if n < 999 => Ok(root.join(format!("{prefix}_{:03}", n + 1))),
        _ => crate::bail!("Слишком много резервных копий с одной меткой времени"),
    }
}

fn rotate(root: &Path, newest: Option<&Path>, log: impl Fn(&str), warnings: &mut Vec<String>) {
    let names = regex::Regex::new(r"^mods_backup_(?:[0-9]{13}|[0-9]{4}-[0-9]{2}-[0-9]{2}_[0-9]{2}-[0-9]{2}-[0-9]{2}(?:_[0-9]{3})?)$").ok();
    let Ok(entries) = fs::read_dir(root) else { warnings.push("Не удалось прочитать список резервных копий".into()); return };
    let mut backups: Vec<_> = entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let path = entry.path();
        if newest == Some(&path) || !names.as_ref()?.is_match(name.to_str()?) { return None; }
        let md = fs::symlink_metadata(&path).ok()?;
        if !md.is_dir() || is_link(&md) { return None; }
        let stamp = name.to_str()?.strip_prefix("mods_backup_")?;
        let time = stamp.parse::<i64>().ok().or_else(|| {
            use chrono::TimeZone;
            let date = chrono::NaiveDateTime::parse_from_str(stamp.get(..19)?, "%Y-%m-%d_%H-%M-%S").ok()?;
            Some(chrono::Local.from_local_datetime(&date).earliest()?.timestamp_millis())
        });
        Some((time, name, path))
    }).collect();
    backups.sort_unstable_by(|a, b| b.cmp(a));
    for (_, name, path) in backups.into_iter().skip(BACKUP_LIMIT - usize::from(newest.is_some())) {
        match fs::remove_dir_all(path) {
            Ok(()) => log(&format!("Удалена старая копия {}", name.to_string_lossy())),
            Err(e) => warnings.push(format!("Не удалось удалить копию {}: {e}", name.to_string_lossy())),
        }
    }
}

fn validate_name(name: &str) -> Res<()> {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| stem.strip_prefix(prefix).is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")));
    if device || !name.to_ascii_lowercase().ends_with(".jar") || name.contains(['/', '\\', ':'])
        || crate::file_name(name) != name {
        crate::bail!("Недопустимое имя файла мода: {name}");
    }
    Ok(())
}

fn io_error(context: &str, e: std::io::Error) -> String {
    if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) {
        format!("{context}: {e}. Закройте Minecraft и повторите. Проверьте права на запись в папку.")
    } else { format!("{context}: {e}") }
}

fn check_game_closed(root: &Path) -> Res<()> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let pids: Vec<_> = system.processes().values().filter_map(|process| {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        matches!(name.as_str(), "java" | "javaw" | "java.exe" | "javaw.exe").then(|| process.pid())
    }).collect();
    if pids.is_empty() { return Ok(()); }
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always).with_cwd(UpdateKind::Always));
    for process in pids.iter().filter_map(|pid| system.process(*pid)) {
        let args = process.cmd();
        let game_dir = args.iter().enumerate().find_map(|(i, arg)| {
            if arg == "--gameDir" { args.get(i + 1).map(|p| Path::new(p).to_owned()) }
            else { arg.to_str()?.strip_prefix("--gameDir=").map(PathBuf::from) }
        });
        let cwd = process.cwd();
        let target = match game_dir {
            Some(path) if path.is_relative() => cwd.map(|cwd| cwd.join(path)),
            Some(path) => Some(path),
            None => cwd.map(PathBuf::from),
        };
        if target.and_then(|path| path.canonicalize().ok()).as_deref() == Some(root) {
            crate::bail!("Minecraft запущен. Закройте Minecraft и повторите");
        }
    }
    Ok(())
}

fn version_order(a: &str, b: &str) -> Ordering {
    let split = |v: &str| {
        let v = v.trim_start_matches(['v', 'V']).split('+').next().unwrap_or("");
        let (release, pre) = v.split_once('-').unwrap_or((v, ""));
        Some((release.split('.').map(str::parse::<u64>).collect::<Result<Vec<_>, _>>().ok()?, pre.to_owned()))
    };
    match (split(a), split(b)) {
        (Some((mut a, suffix_a)), Some((mut b, suffix_b))) => {
            while a.last() == Some(&0) { a.pop(); }
            while b.last() == Some(&0) { b.pop(); }
            let compare_pre = || {
                let identifiers = |s: &str| s.split('.').map(|id| id.parse::<u64>()
                    .map_or_else(|_| (true, 0, id.to_owned()), |n| (false, n, String::new()))).collect::<Vec<_>>();
                identifiers(&suffix_a).cmp(&identifiers(&suffix_b))
            };
            a.cmp(&b).then_with(|| suffix_a.is_empty().cmp(&suffix_b.is_empty())).then_with(compare_pre)
        }
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("mcpanel-mods-{}-{}", std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) { fs::remove_dir_all(&self.0).unwrap(); }
    }

    fn fabric(path: &Path, id: &str, version: &str) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default()).unwrap();
        write!(zip, "{}", serde_json::json!({ "id": id, "version": version })).unwrap();
        zip.finish().unwrap();
    }

    #[tokio::test]
    async fn applies_only_latest_jar_and_rotates_backups_of_previously_managed_mods() {
        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join(".mcpanel-set"), "старый набор").unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let source = dir.0.join("source");
        fs::create_dir(&source).unwrap();
        let mut names = std::collections::BTreeSet::new();
        for i in 0..4 {
            let mut stage = Stage::new(&dir.0).unwrap();
            assert!(Stage::new(&dir.0).is_err());
            for (j, version) in ["1.9", "1.10"].into_iter().enumerate() {
                let input = source.join(format!("{j}.jar"));
                fabric(&input, "example", version);
                let candidate = stage.path("example.jar", j).unwrap();
                stage.copy(&input, &candidate).await.unwrap();
                let duplicate = stage.verify("example.jar", j, None).unwrap();
                assert_eq!(duplicate.map(|d| d.skipped), if j == 0 { None } else { Some(0) });
            }
            let report = stage.publish(".mcpanel-set", "новый набор", true, |_| {}).unwrap();
            let backup = report.backup.unwrap();
            assert!(names.insert(backup.clone()));
            if i == 0 { assert_eq!(fs::read_to_string(backup.join("manual.jar")).unwrap(), "ручной файл"); }
            assert_eq!(crate::modmeta::read_jar(&mods.join("example.jar"))["version"], "1.10");
            assert_eq!(fs::read_dir(&mods).unwrap().count(), 2);
            drop(stage);
            assert!(!dir.0.join("mods.new").exists());
        }
        assert_eq!(names.iter().filter(|path| path.exists()).count(), 3);
    }

    #[tokio::test]
    async fn copy_failure_and_discarded_stage_keep_original_mods() {
        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let stage = Stage::new(&dir.0).unwrap();
        fabric(&stage.path("prepared.jar", 0).unwrap(), "prepared", "1.0");
        stage.copy(&dir.0.join("missing.jar"), &stage.path("next.jar", 1).unwrap()).await.unwrap_err();
        drop(stage);
        assert_eq!(fs::read_to_string(mods.join("manual.jar")).unwrap(), "ручной файл");
        assert!(!dir.0.join("mods.new").exists());
        let next = Stage::new(&dir.0).unwrap();
        assert!(next.publish(".mccollector-pack", "другая сборка", true, |_| {}).unwrap().backup.unwrap().join("manual.jar").exists());
    }

    #[test]
    fn failed_publish_restores_previous_folder() {
        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let stage = Stage::new(&dir.0).unwrap();
        fs::remove_dir(stage.files()).unwrap();
        assert!(stage.publish_prepared(true, |_| {}).is_err());
        assert_eq!(fs::read_to_string(mods.join("manual.jar")).unwrap(), "ручной файл");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn refused_backup_is_removed_only_after_publish() {
        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let stage = Stage::new(&dir.0).unwrap();
        let report = stage.publish(".mccollector-pack", "новая сборка", false, |_| {}).unwrap();
        assert!(report.backup.is_none());
        assert!(report.warnings.is_empty());
        assert!(mods.join(".mccollector-pack").exists());
        assert!(!mods.join("manual.jar").exists());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }
    #[test]
    fn reads_loader_mod_ids_from_jar_metadata() {
        let dir = TestDir::new();
        let metadata = [
            ("quilt.mod.json", r#"{"quilt_loader":{"id":"test_quilt"}}"#, "test_quilt"),
            ("META-INF/mods.toml", "[[ mods ]] # основной мод\nmodId = 'test_forge'\n[[mods]]\nmodId = 'other'", "test_forge"),
            ("META-INF/neoforge.mods.toml", "[[mods]]\nmodId = \"test_neo\"", "test_neo"),
            ("plugin.yml", "name: TestBukkit", "TestBukkit"),
            ("paper-plugin.yml", "name: \"TestPaper\"", "TestPaper"),
        ];
        for (i, (name, body, expected)) in metadata.into_iter().enumerate() {
            let path = dir.0.join(format!("{i}.jar"));
            let mut jar = zip::ZipWriter::new(fs::File::create(&path).unwrap());
            jar.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            jar.write_all(body.as_bytes()).unwrap();
            jar.finish().unwrap();
            assert_eq!(crate::modmeta::read_jar(&path)["id"], expected);
        }
    }

    #[tokio::test]
    #[ignore = "требуется доступ к локальному HTTP-серверу"]
    async fn interrupted_download_does_not_replace_active_folder() {
        use std::{io::Read, net::TcpListener, time::Duration};

        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let mut stage = Stage::new(&dir.0).unwrap();
        fabric(&stage.path("prepared.jar", 0).unwrap(), "prepared", "1.0");
        stage.verify("prepared.jar", 0, None).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..500 {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let _ = socket.read(&mut [0; 1024]);
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\npartial").unwrap();
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) => panic!("{e}"),
                }
            }
            panic!("Не получен локальный HTTP-запрос");
        });
        let path = stage.path("network.jar", 1).unwrap();
        let settings = crate::config();
        crate::configure(crate::Config { proxy: String::new(), ..settings.clone() });
        let result = crate::http::download(&format!("http://{address}/network.jar"), &path, |_| {}).await;
        crate::configure(settings);
        server.join().unwrap();
        assert!(result.unwrap_err().contains("Загрузка прервана"));
        drop(stage);
        assert!(mods.join("manual.jar").exists());
        assert!(!mods.join("prepared.jar").exists());
        assert!(!dir.0.join("mods.new").exists());
    }

    #[test]
    #[ignore = "требуется Java 11 или новее в PATH"]
    fn running_java_with_game_dir_blocks_publication() {
        struct Java(std::process::Child);
        impl Drop for Java {
            fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
        }
        let dir = TestDir::new();
        let mods = dir.0.join("mods");
        fs::create_dir(&mods).unwrap();
        fs::write(mods.join("manual.jar"), "ручной файл").unwrap();
        let java_src = dir.0.join("FakeGame.java");
        fs::write(&java_src, r#"class FakeGame {
            public static void main(String[] args) throws Exception {
                java.nio.file.Files.createFile(java.nio.file.Path.of(args[2]));
                Thread.sleep(30_000);
            }
        }"#).unwrap();
        let ready = dir.0.join("ready");
        let _java = Java(std::process::Command::new("java").arg(&java_src)
            .arg("--gameDir").arg(&dir.0).arg(&ready)
            .stdin(std::process::Stdio::null()).spawn().unwrap());
        for _ in 0..100 {
            if ready.exists() { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(ready.exists(), "тестовая JVM не запустилась");
        let result = Stage::new(&dir.0);
        assert!(matches!(result, Err(e) if e.contains("Minecraft запущен")));
        assert!(mods.join("manual.jar").exists());
        assert!(!dir.0.join("mods.new").exists());
    }

}
