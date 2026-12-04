//! Установка сборки в свой Minecraft: папка mods и профиль загрузчика в лаунчере.
use crate::core::{self, emit, Job, DATA};
use crate::packs;
use mccore::{http, Ctx, Res};
use serde_json::json;
use std::path::PathBuf;

/// Метка папки mods, созданной сборщиком.
const MARK: &str = ".mccollector-pack";

pub fn install(id: &str, keep_backup: bool) -> Res<u64> {
    let p = packs::load(id)?;
    let job = Job::new(format!("Установка «{}» в Minecraft", p.name));
    let jid = job.id;
    tauri::async_runtime::spawn(async move {
        let r: Res<(String, serde_json::Value)> = async {
            let mc = PathBuf::from(core::set_str("minecraftDir"));
            let mut stage = mccore::mods_dir::Stage::new(&mc)?;
            let list: Vec<_> = p.mods.iter().filter(|m| m["client"] != "unsupported").collect();
            let skipped = p.mods.len() - list.len();
            let mut downloaded = 0;
            let mut copied = 0;
            let mut warnings = vec![];
            for (i, m) in list.iter().enumerate() {
                let name = m["file"]["name"].as_str().ok_or("У мода нет имени файла")?;
                let dest = stage.path(name, i)?;
                job.step(Some(&format!("Файл {} из {} · {name}", i + 1, list.len())), Some(i as f64 / list.len() as f64 * 90.0));
                if m["source"] == "file" {
                    stage.copy(&DATA.join("packs").join(&p.id).join("files").join(name), &dest).await?;
                    copied += 1;
                } else {
                    http::download(m["file"]["url"].as_str().unwrap_or(""), &dest, |_| {}).await.map_err(|e| format!("{name}: {e}"))?;
                    downloaded += 1;
                }
                if let Some(sha1) = m["file"]["sha1"].as_str().filter(|s| !s.is_empty()) {
                    let bytes = tokio::fs::read(&dest).await.ctx("Проверка SHA-1")?;
                    if !mccore::sha1_hex(&bytes).eq_ignore_ascii_case(sha1) { mccore::bail!("Контрольная сумма «{name}» не совпадает"); }
                }
                if let Some(duplicate) = stage.verify(name, i, m["file"]["size"].as_u64())? {
                    let old = list[duplicate.skipped]["file"]["name"].as_str().unwrap_or("");
                    warnings.push(format!("Дубликат «{old}»: оставлен «{}»", duplicate.kept));
                }
            }
            let duplicates = warnings.len();
            let report = stage.publish(MARK, &p.name, keep_backup, |line| job.step(Some(line), None))?;
            drop(stage);
            warnings.extend(report.warnings);
            job.step(Some("Профиль загрузчика…"), Some(95.0));
            let note = loader_profile(&p, &mc).await.unwrap_or_else(|e| format!("Загрузчик не установлен: {e}"));
            let backup = report.backup.as_ref().map(|p| p.display().to_string());
            let backup_text = backup.as_deref().map_or_else(|| "копия не сохранена".into(), |p| format!("прежняя папка: {p}"));
            let message = format!("Установлено {} · скачано {downloaded} · скопировано {copied} · пропущено {} · {backup_text}. {note}",
                list.len() - duplicates, skipped + duplicates);
            Ok((message, json!({ "backup": backup, "warnings": warnings })))
        }.await;
        match r {
            Ok((message, report)) => {
                let warnings = report["warnings"].as_array().into_iter().flatten().filter_map(|line| line.as_str()).collect::<Vec<_>>().join("\n");
                let summary = if warnings.is_empty() { message } else { format!("{message}\n{warnings}") };
                job.finish(&Ok(summary.clone()));
                emit(json!({ "type": "installed", "id": p.id, "ok": true, "message": summary, "report": report }));
            }
            Err(e) => {
                job.finish(&Err(e.clone()));
                emit(json!({ "type": "installed", "id": p.id, "ok": false, "message": e }));
            }
        }
    });
    Ok(jid)
}

/// Fabric — профиль в лаунчере напрямую; Forge/NeoForge — открываем официальный установщик.
async fn loader_profile(p: &packs::Pack, mc: &std::path::Path) -> Res<String> {
    let lv = packs::loader_version_or_latest(p).await?;
    match p.loader.as_str() {
        "fabric" | "quilt" => {
            let url = if p.loader == "fabric" { format!("https://meta.fabricmc.net/v2/versions/loader/{}/{lv}/profile/json", p.mc) }
                else { format!("https://meta.quiltmc.org/v3/versions/loader/{}/{lv}/profile/json", p.mc) };
            let prof = http::get_json(&url).await?;
            let vid = prof["id"].as_str().ok_or("Неверный профиль")?.to_string();
            core::write_json(&mc.join("versions").join(&vid).join(format!("{vid}.json")), &prof)?;
            let lpf = mc.join("launcher_profiles.json");
            let mut lp = core::read_json(&lpf).unwrap_or(json!({ "profiles": {} }));
            let now = chrono::Utc::now().to_rfc3339();
            lp["profiles"][format!("mccollector-{}", p.id)] = json!({ "name": p.name, "type": "custom", "lastVersionId": vid, "icon": "Crafting_Table", "created": now, "lastUsed": now });
            core::write_json(&lpf, &lp)?;
            Ok(format!("В лаунчере появился профиль «{}» — выберите его и нажмите «Играть».", p.name))
        }
        l @ ("forge" | "neoforge") => {
            let url = if l == "forge" { let f = format!("{}-{lv}", p.mc); format!("https://maven.minecraftforge.net/net/minecraftforge/forge/{f}/forge-{f}-installer.jar") }
                else { format!("https://maven.neoforged.net/releases/net/neoforged/neoforge/{lv}/neoforge-{lv}-installer.jar") };
            let f = DATA.join("tmp").join(mccore::file_name(&url));
            http::download(&url, &f, |_| {}).await?;
            // установщику нужна Java; если её нет, открываем папку с файлом
            let started = std::process::Command::new("javaw").arg("-jar").arg(&f).current_dir(f.parent().unwrap()).spawn().is_ok();
            if started { Ok(format!("Открыт установщик {} — выберите «Install client» и нажмите OK.", mccore::loader_title(l))) }
            else {
                let _ = tauri_plugin_opener::reveal_item_in_dir(&f);
                Ok(format!("Java не найдена: запустите {} двойным щелчком (папка открыта) и выберите «Install client».", mccore::file_name(&url)))
            }
        }
        _ => Ok(String::new()),
    }
}
