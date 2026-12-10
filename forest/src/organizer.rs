use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::{db, journal};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanItem {
    pub id: i64,
    pub name: String,
    pub from_rel: String,
    pub to_rel: String,
    pub size: u64,
    pub is_dup: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanFolder {
    pub folder_name: String,
    pub label: String,
    pub count: usize,
    pub total_size: u64,
    pub is_dup_bucket: bool,
    pub sample_items: Vec<PlanItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrganizePlan {
    pub legacy_journal: bool,
    pub revision: String,
    pub root: String,
    pub default_target_root: String,
    pub total_files: usize,
    pub dup_files: usize,
    pub dup_wasted_bytes: u64,
    pub folders: Vec<PlanFolder>,
    pub can_undo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyRequest {
    pub revision: String,
    pub mode: String, // "copy" | "move"
    pub target_root: Option<String>,
    pub include_folders: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResult {
    pub applied: usize,
    pub skipped: usize,
    pub errors: usize,
    pub target_root: String,
    pub mode: String,
    pub can_undo: bool,
}

fn sanitize_folder_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == ' ' {
            out.push(ch);
        } else if ch == '·' || ch == '/' || ch == '\\' {
            out.push(' ');
        }
    }
    let collapsed: Vec<&str> = out.split_whitespace().collect();
    let joined = collapsed.join("_");
    if joined.is_empty() {
        "Прочее".to_string()
    } else {
        joined.chars().take(42).collect()
    }
}

struct PlanRow {
    id: i64,
    path: String,
    rel_path: String,
    name: String,
    grove: String,
    size: u64,
    mtime: i64,
    dup_group: Option<String>,
    sx: f64,
    sz: f64,
}

fn compute_full_assignments(
    conn: &Connection,
    root: &Path,
) -> rusqlite::Result<(Vec<PlanFolder>, HashMap<String, Vec<(PlanRow, String)>>)> {
    let sem_groves = db::load_semantic_groves(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, path, rel_path, name, grove, size, mtime, dup_group, sx, sz
         FROM files ORDER BY id ASC",
    )?;
    let mut rows: Vec<PlanRow> = stmt
        .query_map([], |r| {
            Ok(PlanRow {
                id: r.get(0)?,
                path: r.get(1)?,
                rel_path: r.get(2)?,
                name: r.get(3)?,
                grove: r.get(4)?,
                size: r.get::<_, i64>(5)? as u64,
                mtime: r.get(6)?,
                dup_group: r.get(7)?,
                sx: r.get(8)?,
                sz: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    rows.retain_mut(|row| {
        let Ok(relative) = Path::new(&row.path).strip_prefix(root) else { return false; };
        row.rel_path = relative.to_string_lossy().into_owned();
        true
    });

    // Pick canonical original for each dup_group (shortest path depth, then newest mtime)
    let mut dup_best: HashMap<String, i64> = HashMap::new();
    let mut dup_best_key: HashMap<String, (usize, i64)> = HashMap::new();
    for r in &rows {
        if let Some(ref dg) = r.dup_group {
            let depth = r.rel_path.matches('/').count();
            let key = (depth, -r.mtime);
            let better = match dup_best_key.get(dg) {
                None => true,
                Some(&cur) => key < cur,
            };
            if better {
                dup_best_key.insert(dg.clone(), key);
                dup_best.insert(dg.clone(), r.id);
            }
        }
    }

    // Map each semantic grove index -> clean numbered folder name
    let sem_names: Vec<(String, String, f64, f64)> = sem_groves
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let fname = format!("{:02}_{}", i + 1, sanitize_folder_name(&g.label));
            (fname, g.label.clone(), g.x, g.z)
        })
        .collect();

    let mut buckets: HashMap<String, Vec<(PlanRow, String)>> = HashMap::new();
    let mut label_map: HashMap<String, String> = HashMap::new();
    let dup_bucket_name = "99_Дубликаты_на_проверку".to_string();
    label_map.insert(
        dup_bucket_name.clone(),
        "Дубликаты на проверку (оригиналы сохранены)".to_string(),
    );

    for r in rows {
        let is_dup_copy = r
            .dup_group
            .as_ref()
            .and_then(|dg| dup_best.get(dg))
            .is_some_and(|&best_id| best_id != r.id);

        if is_dup_copy {
            let to_rel = format!("{}/{}/{}", dup_bucket_name, sanitize_folder_name(&r.grove), r.name);
            buckets.entry(dup_bucket_name.clone()).or_default().push((r, to_rel));
            continue;
        }

        // Assign to nearest semantic clearing by (sx, sz)
        let mut best_folder = "01_Общая_папка".to_string();
        let mut best_label = "Общая папка".to_string();
        let mut best_d = f64::INFINITY;
        for (fname, lbl, gx, gz) in &sem_names {
            let d = (r.sx - gx).powi(2) + (r.sz - gz).powi(2);
            if d < best_d {
                best_d = d;
                best_folder = fname.clone();
                best_label = lbl.clone();
            }
        }
        label_map.entry(best_folder.clone()).or_insert(best_label);
        let to_rel = format!("{}/{}", best_folder, r.name);
        buckets.entry(best_folder).or_default().push((r, to_rel));
    }

    let mut folders: Vec<PlanFolder> = buckets
        .iter()
        .map(|(fname, items)| {
            let is_dup = fname == &dup_bucket_name;
            let total_size: u64 = items.iter().map(|(r, _)| r.size).sum();
            let sample_items: Vec<PlanItem> = items
                .iter()
                .take(12)
                .map(|(r, to_rel)| PlanItem {
                    id: r.id,
                    name: r.name.clone(),
                    from_rel: r.rel_path.clone(),
                    to_rel: to_rel.clone(),
                    size: r.size,
                    is_dup,
                })
                .collect();
            PlanFolder {
                folder_name: fname.clone(),
                label: label_map.get(fname).cloned().unwrap_or_else(|| fname.clone()),
                count: items.len(),
                total_size,
                is_dup_bucket: is_dup,
                sample_items,
            }
        })
        .collect();

    folders.sort_by(|a, b| {
        a.is_dup_bucket
            .cmp(&b.is_dup_bucket)
            .then_with(|| a.folder_name.cmp(&b.folder_name))
    });

    Ok((folders, buckets))
}

pub fn build_plan(conn: &Connection, root: &Path, revision: String) -> rusqlite::Result<OrganizePlan> {
    let (folders, _) = compute_full_assignments(conn, root)?;
    let total_files: usize = folders.iter().map(|f| f.count).sum();
    let dup_folder = folders.iter().find(|f| f.is_dup_bucket);
    let dup_files = dup_folder.map(|f| f.count).unwrap_or(0);
    let dup_wasted_bytes = dup_folder.map(|f| f.total_size).unwrap_or(0);

    let default_target = root.join("_ЛЕС_Раскладка");
    let legacy_journal = conn.path().and_then(|db| Path::new(db).parent())
        .is_some_and(|parent| parent.join("undo.json").is_file());
    Ok(OrganizePlan {
        legacy_journal,
        revision,
        root: root.to_string_lossy().to_string(),
        default_target_root: default_target.to_string_lossy().to_string(),
        total_files,
        dup_files,
        dup_wasted_bytes,
        folders,
        can_undo: journal::latest(conn, root)?.is_some(),
    })
}

fn unique_dest_path(dst: &Path) -> Option<PathBuf> {
    if !dst.exists() {
        return Some(dst.to_path_buf());
    }
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let stem = dst
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = dst
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 2..10000 {
        let cand = parent.join(format!("{stem}_{i}{ext}"));
        if !cand.exists() {
            return Some(cand);
        }
    }
    None
}

pub fn apply_plan(
    conn: &Connection,
    root: &Path,
    req: &ApplyRequest,
) -> Result<ApplyResult, String> {
    if !matches!(req.mode.as_str(), "move" | "copy") {
        return Err("Неизвестный режим раскладки".into());
    }
    let mode = req.mode.as_str();
    let target = req.target_root.as_deref().filter(|s| !s.trim().is_empty())
        .map(PathBuf::from).unwrap_or_else(|| root.join("_ЛЕС_Раскладка"));
    let (_, buckets) = compute_full_assignments(conn, root).map_err(|e| e.to_string())?;
    if buckets.values().flatten().any(|(r, _)| !Path::new(&r.path).starts_with(root)) {
        return Err("Индекс принадлежит другой папке".into());
    }
    fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    let target_root = target.canonicalize().map_err(|e| e.to_string())?;
    let batch = journal::advance(conn).map_err(|e| e.to_string())?;
    let selected: HashSet<_> = req.include_folders.iter().collect();
    let (mut applied, mut skipped, mut errors) = (0, 0, 0);

    for (folder, items) in buckets {
        if !selected.is_empty() && !selected.contains(&folder) {
            continue;
        }
        for (row, rel) in items {
            let src = Path::new(&row.path);
            if !src.exists() || src.starts_with(&target_root) {
                skipped += 1;
                continue;
            }
            let candidate = target_root.join(rel);
            let parent = candidate.parent().ok_or("Недопустимый путь назначения")?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            if !parent.canonicalize().is_ok_and(|p| p == parent && p.starts_with(&target_root)) {
                errors += 1;
                continue;
            }
            let Some(dst) = unique_dest_path(&candidate) else {
                errors += 1;
                continue;
            };
            if journal::apply_file(conn, batch, root, src, &dst, mode).is_ok() {
                applied += 1;
            } else {
                errors += 1;
            }
        }
    }
    Ok(ApplyResult {
        applied,
        skipped,
        errors,
        mode: mode.to_owned(),
        target_root: target_root.to_string_lossy().into_owned(),
        can_undo: journal::latest(conn, root).map_err(|e| e.to_string())?.is_some(),
    })
}
