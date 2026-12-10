use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Instant, UNIX_EPOCH};

use calamine::{open_workbook, open_workbook_auto, Reader, Sheets};
use quick_xml::events::Event;
use quick_xml::Reader as XmlReader;
use rayon::prelude::*;
use rusqlite::Connection;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::db::{self, PendingFile, TextBatchItem};
use crate::engineering;
use crate::llm::{ClusterSample, LocalLlm};
use crate::model::{
    classify_species, is_ocr_image, is_text_extractable, FileRecord, GroveInfo, IndexProgress,
};
use crate::neural::NeuralEmbedder;
use crate::semantic::{
    compute_semantic_layout, compute_semantic_layout_dyn, embed_document, NeuralIndex, VectorIndex,
    VEC_DIM,
};

const SKIP_DIRS: &[&str] = &[
    ".git",
    "_ЛЕС_Раскладка",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".Spotlight-V100",
    ".Trashes",
];

fn fnv_hash(s: &str) -> u64 {
    let mut h: u64 = 14695981039346656037;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

pub(crate) fn sha256_file(path: &Path) -> Option<String> {
    sha256_open_file(&mut File::open(path).ok()?)
}

pub(crate) fn sha256_open_file(file: &mut File) -> Option<String> {
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Some(format!("{:x}", digest))
}

fn layout_groves(mut groves: Vec<GroveInfo>) -> Vec<GroveInfo> {
    groves.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    let golden_angle: f64 = 2.399963229728653;

    for (i, g) in groves.iter_mut().enumerate() {
        g.radius = (7.5 + (g.count as f64).sqrt() * 2.4).clamp(9.0, 95.0);
        if i == 0 {
            g.x = 0.0;
            g.z = 0.0;
        } else {
            let angle = (i as f64) * golden_angle;
            let dist = 24.0 + (i as f64).sqrt() * 36.0;
            g.x = angle.cos() * dist;
            g.z = angle.sin() * dist;
        }
    }

    let padding = 14.0;
    for _ in 0..80 {
        let mut moved = false;
        for i in 0..groves.len() {
            for j in (i + 1)..groves.len() {
                let dx = groves[j].x - groves[i].x;
                let dz = groves[j].z - groves[i].z;
                let dist = (dx * dx + dz * dz).sqrt().max(0.01);
                let min_dist = groves[i].radius + groves[j].radius + padding;
                if dist < min_dist {
                    let push = (min_dist - dist) * 0.52;
                    let nx = dx / dist;
                    let nz = dz / dist;
                    if i == 0 {
                        groves[j].x += nx * push * 2.0;
                        groves[j].z += nz * push * 2.0;
                    } else {
                        groves[i].x -= nx * push;
                        groves[i].z -= nz * push;
                        groves[j].x += nx * push;
                        groves[j].z += nz * push;
                    }
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }

    groves
}

fn find_ocr_binary() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("les-ocr");
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    let fallback = PathBuf::from("target/release/les-ocr");
    if fallback.exists() {
        return Some(fallback);
    }
    None
}

fn refresh_semantic_layout(
    db_conn: &Arc<Mutex<Connection>>,
    vectors: &Arc<RwLock<VectorIndex>>,
) {
    let snap = vectors.read().unwrap().snapshot();
    if snap.is_empty() {
        return;
    }
    let vec_map: HashMap<i64, [f32; VEC_DIM]> = snap.into_iter().collect();
    let meta = {
        let conn = db_conn.lock().unwrap();
        db::load_all_for_semantic_topics(&conn).unwrap_or_default()
    };
    let docs: Vec<(i64, String, u64, [f32; VEC_DIM])> = meta
        .into_iter()
        .filter_map(|(id, text, sz)| vec_map.get(&id).map(|v| (id, text, sz, *v)))
        .collect();

    let (coords, sem_groves) = compute_semantic_layout(&docs);
    let mut conn = db_conn.lock().unwrap();
    if let Err(e) = db::update_semantic_layout(&mut conn, &coords, &sem_groves) {
        eprintln!("update_semantic_layout error: {e}");
    }
}

pub fn run_full_index(
    root: PathBuf,
    roots: Vec<PathBuf>,
    archive_scratch: PathBuf,
    db_conn: Arc<Mutex<Connection>>,
    vectors: Arc<RwLock<VectorIndex>>,
    neural: Arc<RwLock<NeuralIndex>>,
    embedder: Arc<NeuralEmbedder>,
    llm: Arc<LocalLlm>,
    semantic_enabled: Arc<AtomicBool>,
    progress: Arc<RwLock<IndexProgress>>,
    generation: Arc<AtomicU64>,
    my_gen: u64,
    readers: crate::DocumentReaders,
) {
    let is_stale = || generation.load(Ordering::SeqCst) != my_gen;

    let scan_start = Instant::now();
    {
        let mut p = progress.write().unwrap();
        p.started_generation = Some(my_gen);
        p.completed_generation = None;
        p.phase = "scanning".to_string();
        p.root = root.to_string_lossy().to_string();
        p.total_files = 0;
        p.text_extracted = 0;
        p.text_total = 0;
        p.ocr_done = 0;
        p.ocr_total = 0;
        p.neural_done = 0;
        p.neural_total = 0;
        p.vec_bytes = 0;
        p.scan_ms = 0;
        p.extract_ms = 0;
        p.ocr_ms = 0;
        p.neural_ms = 0;
    }
    neural.write().unwrap().clear();

    let now_ts = chrono::Utc::now().timestamp();
    let mut raw_files: Vec<FileRecord> = Vec::with_capacity(4096);
    let has_ocr = find_ocr_binary().is_some();

    let multiple = roots.len() > 1;
    let mut prefixes = HashSet::new();
    let mut connected = Vec::new();
    for path in &roots {
        if path.canonicalize().ok().as_ref() != Some(path) || !path.is_dir() { continue; }
        let name = path.file_name().and_then(|part| part.to_str()).unwrap_or("Папка");
        let prefix = if !multiple {
            None
        } else if prefixes.insert(name.to_owned()) {
            Some(name.to_owned())
        } else {
            Some((2..).map(|n| format!("{name} ({n})")).find(|label| prefixes.insert(label.clone())).unwrap())
        };
        connected.push((path, prefix));
    }
    let mut seen = HashSet::new();
    for (source_root, prefix, entry) in connected.iter().flat_map(|(source_root, prefix)| {
        WalkDir::new(source_root).follow_links(false).into_iter().filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.depth() > 0 && name.starts_with('.') {
                return false;
            }
            if e.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()) {
                return false;
            }
            true
        }).flatten().map(move |entry| (source_root, prefix, entry))
    })
    {
        if is_stale() {
            return;
        }
        if !entry.file_type().is_file() || !seen.insert(entry.path().to_path_buf()) {
            continue;
        }
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let rel = match path.strip_prefix(source_root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let logical_path;
        let rel = if let Some(prefix) = prefix {
            logical_path = Path::new(prefix).join(rel);
            logical_path.as_path()
        } else { rel };
        let rel_path = rel.to_string_lossy().to_string();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with('.') || name.is_empty() {
            continue;
        }
        let dir_rel = rel
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let grove = rel
            .components()
            .next()
            .and_then(|c| {
                if rel.components().count() <= 1 {
                    None
                } else {
                    Some(c.as_os_str().to_string_lossy().to_string())
                }
            })
            .unwrap_or_else(|| "Корень папки".to_string());

        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let species = classify_species(&ext).to_string();
        let size = meta.len();
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();
        let mtime = modified.as_secs() as i64;

        let age_days = ((now_ts - mtime).max(0) as f64) / 86400.0;
        let freshness = (1.0 / (1.0 + age_days / 180.0)).clamp(0.08, 1.0);

        let height = if size == 0 {
            2.4
        } else {
            (2.4 + ((size as f64).log2() - 9.0).max(0.0) * 0.58).clamp(2.4, 14.5)
        };

        let extract_limit = match ext.as_str() {
            _ if crate::archive::supports_path(path) => crate::archive::MAX_ARCHIVE,
            "pdf" if readers.pdf.is_some() => 512 * 1024 * 1024,
            "doc" if readers.legacy_word.is_some() => 100 * 1024 * 1024,
            ext if readers.engineering(ext).is_some() => 1024 * 1024 * 1024,
            _ => 30 * 1024 * 1024,
        };
        let extractable = is_text_extractable(&ext) || crate::archive::supports_path(path)
            || ext == "doc" && readers.legacy_word.is_some();
        let text_status = if extractable && size > 0 && size <= extract_limit {
            "pending".to_string()
        } else if has_ocr && is_ocr_image(&ext) && size >= 8 * 1024 && size <= 25 * 1024 * 1024 {
            "ocr_pending".to_string()
        } else {
            "skipped".to_string()
        };

        raw_files.push(FileRecord {
            id: 0,
            path: path.to_string_lossy().to_string(),
            rel_path,
            name,
            dir_rel,
            grove,
            ext,
            species,
            size,
            mtime,
            mtime_ns: modified.subsec_nanos(),
            hash: None,
            dup_group: None,
            dup_count: 1,
            version_group: None,
            version_count: 1,
            is_latest_version: true,
            x: 0.0,
            z: 0.0,
            sx: 0.0,
            sz: 0.0,
            height,
            freshness,
            text_status,
            text_len: 0,
            snippet_preview: String::new(),
        });
    }

    if is_stale() {
        return;
    }

    // Fast exact duplicate detection
    let mut size_buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, f) in raw_files.iter().enumerate() {
        if f.size > 0 {
            size_buckets.entry(f.size).or_default().push(idx);
        }
    }
    let dup_candidates: Vec<usize> = size_buckets
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();

    let hashed: Vec<(usize, Option<String>)> = dup_candidates
        .par_iter()
        .map(|&idx| (idx, sha256_file(Path::new(&raw_files[idx].path))))
        .collect();

    let mut hash_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, h) in hashed {
        if let Some(hash_str) = h {
            raw_files[idx].hash = Some(hash_str.clone());
            hash_groups.entry(hash_str).or_default().push(idx);
        }
    }

    let mut dup_files = 0usize;
    let mut dup_groups = 0usize;
    let mut dup_wasted_bytes = 0u64;
    for (h, indices) in hash_groups {
        if indices.len() > 1 {
            dup_groups += 1;
            let count = indices.len() as u32;
            let file_size = raw_files[indices[0]].size;
            dup_files += indices.len();
            dup_wasted_bytes += file_size * (indices.len() as u64 - 1);
            let group_id = h;
            for idx in indices {
                raw_files[idx].dup_group = Some(group_id.clone());
                raw_files[idx].dup_count = count;
            }
        }
    }

    // Automatic Version Chain Detection (e.g., Договор_v1.docx, Договор_финал (2).docx, Здание ИЦ (март 2021г.).xlsx)
    let mut ver_buckets: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, f) in raw_files.iter().enumerate() {
        let stem = normalize_version_stem(&f.name);
        if stem.chars().count() >= 4 {
            ver_buckets.entry(stem).or_default().push(idx);
        }
    }
    for (stem_key, mut idxs) in ver_buckets {
        if idxs.len() < 2 {
            continue;
        }
        // Only treat as version chain if there are at least 2 distinct filenames or sizes/hashes (not pure exact duplicates)
        let distinct_names: std::collections::HashSet<&str> =
            idxs.iter().map(|&i| raw_files[i].name.as_str()).collect();
        let distinct_sizes: std::collections::HashSet<u64> =
            idxs.iter().map(|&i| raw_files[i].size).collect();
        if distinct_names.len() < 2 && distinct_sizes.len() < 2 {
            continue;
        }
        idxs.sort_by(|&a, &b| {
            raw_files[b]
                .mtime
                .cmp(&raw_files[a].mtime)
                .then_with(|| raw_files[b].size.cmp(&raw_files[a].size))
        });
        let vcount = idxs.len() as u32;
        let vg_id = format!("v_{:012x}", fnv_hash(&stem_key) & 0xffffffffffff);
        for (rank, &idx) in idxs.iter().enumerate() {
            raw_files[idx].version_group = Some(vg_id.clone());
            raw_files[idx].version_count = vcount;
            raw_files[idx].is_latest_version = rank == 0;
        }
    }

    // Build folder groves & organic layout
    let mut grove_map: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, f) in raw_files.iter().enumerate() {
        grove_map.entry(f.grove.clone()).or_default().push(idx);
    }

    let mut groves: Vec<GroveInfo> = grove_map
        .iter()
        .map(|(label, idxs)| {
            let total_size: u64 = idxs.iter().map(|&i| raw_files[i].size).sum();
            GroveInfo {
                id: label.clone(),
                label: label.clone(),
                count: idxs.len(),
                total_size,
                x: 0.0,
                z: 0.0,
                radius: 10.0,
            }
        })
        .collect();
    groves = layout_groves(groves);

    let golden_angle: f64 = 2.399963229728653;
    for g in &groves {
        if let Some(idxs) = grove_map.get_mut(&g.label) {
            idxs.sort_by(|&a, &b| {
                raw_files[a]
                    .species
                    .cmp(&raw_files[b].species)
                    .then_with(|| raw_files[a].dir_rel.cmp(&raw_files[b].dir_rel))
                    .then_with(|| raw_files[a].name.cmp(&raw_files[b].name))
            });
            let count = idxs.len().max(1) as f64;
            for (local_i, &file_idx) in idxs.iter().enumerate() {
                let h = fnv_hash(&raw_files[file_idx].rel_path);
                let jitter_a = ((h & 0xFFFF) as f64 / 65535.0 - 0.5) * 0.24;
                let jitter_r = (((h >> 16) & 0xFFFF) as f64 / 65535.0 - 0.5) * 0.08;
                let angle = (local_i as f64) * golden_angle + jitter_a;
                let r_norm = (((local_i as f64) + 0.5) / count).sqrt();
                let r = (r_norm + jitter_r).clamp(0.02, 0.98) * (g.radius - 2.0);
                raw_files[file_idx].x = g.x + angle.cos() * r;
                raw_files[file_idx].z = g.z + angle.sin() * r;
            }
        }
    }

    // Initial 192-dim semantic embeddings from filenames/paths + initial semantic layout
    let initial_vecs: Vec<[f32; VEC_DIM]> = raw_files
        .par_iter()
        .map(|f| embed_document(&f.name, &f.rel_path, &f.grove, &f.species, ""))
        .collect();

    let sem_input: Vec<(i64, String, u64, [f32; VEC_DIM])> = raw_files
        .iter()
        .enumerate()
        .map(|(i, f)| (i as i64, format!("{} {}", f.name, f.grove), f.size, initial_vecs[i]))
        .collect();
    let (sem_coords_idx, sem_groves) = compute_semantic_layout(&sem_input);
    for (i, f) in raw_files.iter_mut().enumerate() {
        if let Some(&(sx, sz)) = sem_coords_idx.get(&(i as i64)) {
            f.sx = sx;
            f.sz = sz;
        } else {
            f.sx = f.x;
            f.sz = f.z;
        }
    }

    let total_files = raw_files.len();
    let total_size: u64 = raw_files.iter().map(|f| f.size).sum();
    let recipe = format!(
        "forest.readers.v4:{}:{}:{}:{}:{}:{}:{}",
        readers.pdf.is_some(), readers.dwg.is_some(), readers.rvt.is_some(),
        readers.ifc.is_some(), readers.legacy_word.is_some(), readers.office.is_some(), has_ocr
    );

    // Save Phase 1 to SQLite & VectorIndex
    let inserted_ids = {
        let mut conn = db_conn.lock().unwrap();
        if is_stale() { return; }
        let result = db::replace_scan(&mut conn, &raw_files, &groves, &sem_groves, &recipe);
        match result {
            Ok(ids) => ids,
            Err(error) => {
                eprintln!("Не удалось записать индекс: {error}");
                progress.write().unwrap().phase = "error".into();
                return;
            }
        }
    };
    let text_total = raw_files.iter().zip(&inserted_ids).filter(|(file, (_, reused))|
        !reused && file.text_status == "pending").count();
    let ocr_total = raw_files.iter().zip(&inserted_ids).filter(|(file, (_, reused))|
        !reused && file.text_status == "ocr_pending").count();

    {
        let conn = db_conn.lock().unwrap();
        let mut vidx = vectors.write().unwrap();
        vidx.clear();
        for ((file, &(id, reused)), vector) in raw_files.iter().zip(&inserted_ids).zip(&initial_vecs) {
            let vector = if reused {
                let content = db::load_indexed_text(&conn, id).unwrap_or_default();
                embed_document(&file.name, &file.rel_path, &file.grove, &file.species, &content)
            } else {
                *vector
            };
            vidx.upsert(id, vector);
        }
    }

    let scan_ms = scan_start.elapsed().as_millis() as u64;
    let species_counts = {
        let conn = db_conn.lock().unwrap();
        db::load_species_counts(&conn).unwrap_or_default()
    };

    {
        let mut p = progress.write().unwrap();
        p.phase = if text_total > 0 {
            "extracting".to_string()
        } else if ocr_total > 0 {
            "ocr".to_string()
        } else {
            "embedding".to_string()
        };
        p.total_files = total_files;
        p.total_size = total_size;
        p.text_extracted = 0;
        p.text_total = text_total;
        p.ocr_done = 0;
        p.ocr_total = ocr_total;
        p.dup_files = dup_files;
        p.dup_groups = dup_groups;
        p.dup_wasted_bytes = dup_wasted_bytes;
        p.scan_ms = scan_ms;
        p.species = species_counts;
        p.groves = groves;
    }

    eprintln!(
        "[ЛЕС] Фаза 1 за {} мс: {} файлов, {} дублей ({:.1} МБ), текст: {}, OCR: {}",
        scan_ms,
        total_files,
        dup_files,
        dup_wasted_bytes as f64 / (1024.0 * 1024.0),
        text_total,
        ocr_total
    );

    // Phase 2a: Parallel text extraction
    let extract_start = Instant::now();
    let pending = {
        let conn = db_conn.lock().unwrap();
        db::load_pending_by_status(&conn, "pending").unwrap_or_default()
    };

    let mut last_dwg_duplicate = None;
    let mut reused_dwg_copies = 0;
    let mut done = 0usize;
    let publish = |results: &[(TextBatchItem, Option<[f32; VEC_DIM]>)]| {
        if results.is_empty() { return true; }
        let mut conn = db_conn.lock().unwrap();
        if is_stale() { return false; }
        if let Err(error) = db::update_text_batch(&mut conn, results.iter().map(|(item, _)| item)) {
            eprintln!("Не удалось записать извлечённый текст: {error}");
            progress.write().unwrap().phase = "error".into();
            return false;
        }
        let mut vidx = vectors.write().unwrap();
        for (item, vector) in results {
            if let Some(vector) = vector { vidx.upsert(item.id, *vector); }
        }
        true
    };
    for chunk in pending.chunks(32) {
        if is_stale() {
            return;
        }
        let with_vector = |pf: &PendingFile, mut item: TextBatchItem| {
            if crate::api::source_stamp(Path::new(&pf.path)).ok() != Some(pf.stamp)
            {
                item = TextBatchItem {
                    id: pf.id,
                    status: "error",
                    content: String::new(),
                    preview: String::new(),
                    pdf: None,
                    archive: None,
                    publication: None,
                    engineering_coverage: None,
                    engineering_excerpt: None,
                    project_data: None,
                };
            }
            let vec = (!item.content.is_empty()).then(|| {
                embed_document(&pf.name, &pf.rel_path, &pf.grove, &pf.species, &item.content)
            });
            (item, vec)
        };
        // The native format worker owns one session. Parallel submissions to it
        // spend their per-file timeout waiting behind unrelated drawings.
        let (serial, parallel): (Vec<_>, Vec<_>) = chunk.iter()
            .partition(|file| readers.format_worker(&file.ext).is_some()
                || readers.office_reader(&file.ext).is_some()
                || file.ext == "pdf" && readers.pdf.is_some()
                || crate::archive::supports_path(Path::new(&file.path)));
        let results: Vec<_> = parallel.into_par_iter().map(|pf| {
            with_vector(pf, extract_file_text(pf.id, Path::new(&pf.path), &pf.ext, readers))
        }).collect();
        if !publish(&results) { return; }
        drop(results);
        // Publish each native file as it completes. Holding a whole batch of
        // decoded models would multiply the per-file search-text budget.
        for pf in serial.into_iter().take_while(|_| !is_stale()) {
            let (item, reused) = if crate::archive::supports_path(Path::new(&pf.path)) {
                (extract_archive(pf.id, Path::new(&pf.path), readers, &archive_scratch, None), false)
            } else {
                extract_native_file(pf, readers, &mut last_dwg_duplicate)
            };
            reused_dwg_copies += usize::from(reused);
            if !publish(&[with_vector(pf, item)]) { return; }
        }
        if is_stale() {
            return;
        }

        done += chunk.len();
        {
            let mut p = progress.write().unwrap();
            p.text_extracted = done;
            p.extract_ms = extract_start.elapsed().as_millis() as u64;
        }
    }

    if is_stale() {
        return;
    }
    let extract_ms = extract_start.elapsed().as_millis() as u64;
    eprintln!("[ЛЕС] Фаза 2a (текст) за {} мс: {} документов", extract_ms, text_total);
    if reused_dwg_copies > 0 {
        eprintln!("{}", serde_json::json!({"event":"folder_dwg_duplicate_reuse","files":reused_dwg_copies}));
    }

    // Refresh semantic layout after text extraction
    refresh_semantic_layout(&db_conn, &vectors);

    // Phase 2b: Native Apple Vision OCR for images/screenshots
    if ocr_total > 0 {
        if let Some(ocr_bin) = find_ocr_binary() {
            {
                let mut p = progress.write().unwrap();
                p.phase = "ocr".to_string();
                p.text_extracted = text_total;
                p.extract_ms = extract_ms;
            }
            let ocr_start = Instant::now();
            let pending_ocr = {
                let conn = db_conn.lock().unwrap();
                db::load_pending_by_status(&conn, "ocr_pending").unwrap_or_default()
            };

            let mut ocr_done = 0usize;
            // Process in batches of 32 images across 4 parallel Vision workers
            for batch in pending_ocr.chunks(32) {
                if is_stale() {
                    return;
                }
                let sub_chunks: Vec<&[PendingFile]> = batch.chunks(8).collect();
                let ocr_results: Vec<(TextBatchItem, Option<[f32; VEC_DIM]>)> = sub_chunks
                    .par_iter()
                    .flat_map(|sub| run_ocr_worker(&ocr_bin, sub))
                    .collect();

                {
                    let mut conn = db_conn.lock().unwrap();
                    let _ = db::update_text_batch(&mut conn, ocr_results.iter().map(|(item, _)| item));
                }
                {
                    let mut vidx = vectors.write().unwrap();
                    for (it, vopt) in &ocr_results {
                        if let Some(v) = vopt {
                            vidx.upsert(it.id, *v);
                        }
                    }
                }

                ocr_done += batch.len();
                {
                    let mut p = progress.write().unwrap();
                    p.ocr_done = ocr_done;
                    p.ocr_ms = ocr_start.elapsed().as_millis() as u64;
                }
            }

            if is_stale() {
                return;
            }
            let ocr_ms = ocr_start.elapsed().as_millis() as u64;
            eprintln!("[ЛЕС] Фаза 2b (Apple Vision OCR) за {} мс: {} изображений", ocr_ms, ocr_done);
            refresh_semantic_layout(&db_conn, &vectors);
        }
    }

    if is_stale() {
        return;
    }

    // Phase 3: Full neural int8 embeddings — opt-in only (not run automatically on folder open).
    let run_semantic = semantic_enabled.load(Ordering::SeqCst);
    if run_semantic && embedder.is_available() && total_files > 0 {
        let neural_start = Instant::now();
        let all_docs = {
            let conn = db_conn.lock().unwrap();
            db::load_all_for_semantic_topics(&conn).unwrap_or_default()
        };
        let n_total = all_docs.len();
        {
            let mut p = progress.write().unwrap();
            p.phase = "embedding".to_string();
            p.text_extracted = text_total;
            p.ocr_done = ocr_total;
            p.neural_done = 0;
            p.neural_total = n_total;
        }

        let mut n_done = 0usize;
        for batch in all_docs.chunks(256) {
            if is_stale() {
                return;
            }
            let texts: Vec<String> = batch
                .iter()
                .map(|(_, txt, _)| txt.chars().take(900).collect())
                .collect();
            if let Some(vecs) = embedder.embed_passages(&texts) {
                let pairs: Vec<_> = batch.iter().zip(vecs).map(|((id, _, _), v)| (*id, v)).collect();
                let saved = db::save_neural_vec_batch(&mut db_conn.lock().unwrap(), &pairs);
                if saved.is_ok() {
                    let mut nidx = neural.write().unwrap();
                    n_done += pairs.len();
                    for (id, vector) in pairs {
                        nidx.upsert(id, vector);
                    }
                }
            }
            let vbytes = neural.read().unwrap().total_bytes();
            {
                let mut p = progress.write().unwrap();
                p.neural_done = n_done;
                p.vec_bytes = vbytes;
                p.neural_ms = neural_start.elapsed().as_millis() as u64;
            }
        }

        if is_stale() {
            return;
        }
        // Index additional mid/tail passage chunks for long documents (> 1,100 chars)
        // so semantic search finds facts in the middle/end of multi-page files.
        let long_docs = {
            let conn = db_conn.lock().unwrap();
            db::load_long_doc_chunks(&conn).unwrap_or_default()
        };
        if !long_docs.is_empty() {
            let mut extra_chunks: Vec<(i64, String, String)> = Vec::new();
            for (id, name, content) in long_docs {
                for (passage, excerpt) in build_long_doc_chunks(&name, &content) {
                    extra_chunks.push((id, passage, excerpt));
                }
            }
            let mut chunk_done = 0usize;
            for batch in extra_chunks.chunks(256) {
                if is_stale() {
                    return;
                }
                let texts: Vec<String> = batch.iter().map(|(_, p, _)| p.clone()).collect();
                if let Some(vecs) = embedder.embed_passages(&texts) {
                    let mut nidx = neural.write().unwrap();
                    for ((id, _, excerpt), vec) in batch.iter().zip(vecs) {
                        nidx.add_chunk(*id, vec, excerpt.clone());
                        chunk_done += 1;
                    }
                }
            }
            if chunk_done > 0 {
                eprintln!("[ЛЕС] Фаза 3b (чанки длинных документов): {} фрагментов", chunk_done);
            }
        }

        if is_stale() {
            return;
        }
        // Recompute semantic clearings using the real neural vectors (e.g. 1024-dim BGE-M3)!
        let snap = neural.read().unwrap().snapshot_f32();
        if !snap.is_empty() {
            let docs_dyn: Vec<(i64, String, u64, Vec<f32>)> = all_docs
                .into_iter()
                .filter_map(|(id, txt, sz)| snap.get(&id).map(|v| (id, txt, sz, v.clone())))
                .collect();
            let (coords, mut sem_groves, cluster_samples) = compute_semantic_layout_dyn(&docs_dyn);
            if llm.is_available() && !cluster_samples.is_empty() && !is_stale() {
                let req_clusters: Vec<ClusterSample> = cluster_samples
                    .into_iter()
                    .map(|(id, samples)| ClusterSample { id, samples })
                    .collect();
                if let Some(labels) = llm.label_topics(&req_clusters) {
                    for g in &mut sem_groves {
                        if let Some(nice) = labels.get(&g.id) {
                            let clean = nice.trim();
                            if !clean.is_empty() {
                                g.label = clean.to_string();
                            }
                        }
                    }
                    eprintln!("[ЛЕС] LLM назвала {} смысловых тем", labels.len());
                }
            }
            let mut conn = db_conn.lock().unwrap();
            let _ = db::update_semantic_layout(&mut conn, &coords, &sem_groves);
        }
        let neural_ms = neural_start.elapsed().as_millis() as u64;
        let vbytes = neural.read().unwrap().total_bytes();
        eprintln!(
            "[ЛЕС] Фаза 3 (Нейро-векторы int8) за {} мс: {} файлов ({:.2} МБ в SQLite)",
            neural_ms,
            n_done,
            vbytes as f64 / (1024.0 * 1024.0)
        );
    }

    if is_stale() {
        return;
    }
    // Truncate SQLite WAL after indexing so repeated reindex of unchanged files
    // does not accumulate unbounded WAL bytes on disk.
    if let Ok(conn) = db_conn.lock() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    let vbytes = neural.read().unwrap().total_bytes();
    let sem_on = semantic_enabled.load(Ordering::SeqCst);
    {
        let mut p = progress.write().unwrap();
        p.neural_total = if sem_on { total_files } else { 0 };
        p.semantic_enabled = sem_on;
        p.completed_generation = Some(my_gen);
        p.phase = "ready".to_string();
        p.text_extracted = text_total;
        p.ocr_done = ocr_total;
        p.vec_bytes = vbytes;
        p.extract_ms = extract_ms;
    }
}

#[derive(Deserialize)]
struct OcrLine {
    path: String,
    text: String,
}

fn run_ocr_worker(ocr_bin: &Path, files: &[PendingFile]) -> Vec<(TextBatchItem, Option<[f32; VEC_DIM]>)> {
    let mut out = Vec::with_capacity(files.len());
    let mut by_path: HashMap<&str, &PendingFile> = HashMap::new();
    for f in files {
        by_path.insert(f.path.as_str(), f);
    }

    let mut child = match Command::new(ocr_bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return out,
    };

    if let Some(mut stdin) = child.stdin.take() {
        for f in files {
            let _ = writeln!(stdin, "{}", f.path);
        }
    }

    let mut seen_ids = std::collections::HashSet::new();
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines().flatten() {
            if let Ok(parsed) = serde_json::from_str::<OcrLine>(&line) {
                if let Some(pf) = by_path.get(parsed.path.as_str()) {
                    seen_ids.insert(pf.id);
                    let trimmed = parsed.text.trim();
                    if trimmed.is_empty() {
                        out.push((
                            TextBatchItem {
                                id: pf.id,
                                status: "empty",
                                content: String::new(),
                                preview: String::new(),
                                pdf: None,
                                archive: None,
                                publication: None,
                                engineering_coverage: None,
                                project_data: None,
                                engineering_excerpt: None,
                            },
                            None,
                        ));
                    } else {
                        let capped = truncate_chars(trimmed, 30_000);
                        let preview = format!("Текст на изображении: {}", clean_snippet(&capped));
                        let vec = embed_document(&pf.name, &pf.rel_path, &pf.grove, &pf.species, &capped);
                        out.push((
                            TextBatchItem {
                                id: pf.id,
                                status: "ocr",
                                content: capped,
                                preview,
                                pdf: None,
                                archive: None,
                                publication: None,
                                engineering_coverage: None,
                                project_data: None,
                                engineering_excerpt: None,
                            },
                            Some(vec),
                        ));
                    }
                }
            }
        }
    }
    let _ = child.wait();

    // Mark any unreturned files as empty so they don't stay pending
    for f in files {
        if !seen_ids.contains(&f.id) {
            out.push((
                TextBatchItem {
                    id: f.id,
                    status: "empty",
                    content: String::new(),
                    preview: String::new(),
                    pdf: None,
                    archive: None,
                    publication: None,
                    engineering_coverage: None,
                    project_data: None,
                    engineering_excerpt: None,
                },
                None,
            ));
        }
    }
    out
}

fn is_boilerplate_line(line: &str) -> bool {
    let l = line.trim();
    if l.chars().count() < 8 {
        return true;
    }
    let low = l.to_lowercase();
    low.starts_with("#pragma")
        || low.starts_with("#include")
        || low.starts_with("#ifndef")
        || low.starts_with("#define")
        || low.starts_with("import ")
        || low.starts_with("from ")
        || low.starts_with("using ")
        || low.starts_with("use ")
        || low.starts_with("// copyright")
        || low.starts_with("/* copyright")
        || low.starts_with("http://")
        || low.starts_with("https://")
        || low.contains("взам. инв.")
        || low.contains("подп. и дата")
        || low.contains("инв. n")
        || low.starts_with("формат a")
        || l.chars().filter(|c| c.is_alphabetic()).count() < 5
}

fn summarize_code(ext: &str, text: &str) -> String {
    let mut doc_line = String::new();
    let mut symbols: Vec<String> = Vec::new();
    for raw in text.lines().take(250) {
        let l = raw.trim();
        if l.is_empty() || is_boilerplate_line(l) {
            continue;
        }
        if doc_line.is_empty() && (l.starts_with("///") || l.starts_with("//!") || l.starts_with("# ")) {
            let clean = l.trim_start_matches(['/', '!', '#', '*', ' ']).trim();
            if clean.chars().count() >= 12 {
                doc_line = clean.chars().take(120).collect();
            }
        }
        for kw in ["class ", "struct ", "enum ", "interface ", "fn ", "def ", "function ", "pub fn ", "pub struct "] {
            if let Some(pos) = l.find(kw) {
                let rest = l[pos + kw.len()..].trim();
                let ident: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if ident.len() >= 3 && !symbols.contains(&ident) && symbols.len() < 6 {
                    symbols.push(ident);
                }
            }
        }
    }
    let mut parts = Vec::new();
    parts.push(format!("Код .{}", ext));
    if !doc_line.is_empty() {
        parts.push(doc_line);
    }
    if !symbols.is_empty() {
        parts.push(format!("Символы: {}", symbols.join(", ")));
    }
    if parts.len() == 1 {
        return clean_snippet(text);
    }
    parts.join(" · ")
}

fn summarize_dwg(text: &str) -> String {
    let mut title = String::new();
    let mut layers = String::new();
    let mut saved_labels = Vec::new();
    let mut saved_layers = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Надписи и штамп: ") {
            let good: Vec<&str> = rest
                .split(" | ")
                .map(str::trim)
                .filter(|s| {
                    let len = s.chars().count();
                    len >= 6
                        && len <= 90
                        && !is_boilerplate_line(s)
                        && s.chars().filter(|c| c.is_alphabetic()).count() >= 5
                })
                .take(3)
                .collect();
            if !good.is_empty() {
                title = good.join("; ");
            }
        } else if let Some(rest) = line.strip_prefix("Слои DWG: ") {
            let top_layers: Vec<&str> = rest.split(", ").take(5).collect();
            if !top_layers.is_empty() {
                layers = format!("Слои: {}", top_layers.join(", "));
            }
        } else if let Some(label) = line.strip_prefix("properties / text: ") {
            if saved_labels.len() < 3 && label.chars().count() <= 90
                && !is_boilerplate_line(label) && !saved_labels.contains(&label)
            {
                saved_labels.push(label);
            }
        } else if let Some(layer) = line.strip_prefix("properties / layer: ") {
            if saved_layers.len() < 5 && !saved_layers.contains(&layer) {
                saved_layers.push(layer);
            }
        }
    }
    if title.is_empty() {
        title = saved_labels.join("; ");
    }
    if layers.is_empty() && !saved_layers.is_empty() {
        layers = format!("Слои: {}", saved_layers.join(", "));
    }
    match (title.is_empty(), layers.is_empty()) {
        (false, false) => format!("Чертёж: {title} · {layers}"),
        (false, true) => format!("Чертёж: {title}"),
        (true, false) => format!("Чертёж DWG · {layers}"),
        (true, true) => clean_snippet(text),
    }
}

fn summarize_excel(text: &str) -> String {
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| l.chars().count() >= 3 && l.chars().any(|c| c.is_alphabetic()))
        .take(4)
        .collect();
    if lines.is_empty() {
        return clean_snippet(text);
    }
    let first = lines.remove(0);
    if lines.is_empty() {
        format!("Таблица · Лист «{}»", first.chars().take(60).collect::<String>())
    } else {
        let joined: String = lines.join(" · ").chars().take(150).collect();
        format!("Таблица · Лист «{}»: {}", first.chars().take(40).collect::<String>(), joined)
    }
}

/// Extractive key-sentence summary (skips boilerplate headers & picks highest information-density sentences).
fn build_smart_summary(ext: &str, text: &str) -> String {
    match ext {
        "dwg" | "dxf" => return summarize_dwg(text),
        "xlsx" | "xlsm" | "xls" | "xlsb" | "ods" => return summarize_excel(text),
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "c" | "cpp" | "cc" | "h" | "hpp" | "go"
        | "java" | "kt" | "swift" | "cs" | "php" | "rb" | "sh" | "sql" | "asm" | "s" => {
            return summarize_code(ext, text);
        }
        _ => {}
    }

    // Score candidate sentences by unique meaningful word density (classic extractive summary)
    let mut word_freq: HashMap<String, usize> = HashMap::new();
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .take(1500)
    {
        let low = w.to_lowercase();
        if low.chars().count() >= 4 && !low.chars().all(|c| c.is_ascii_digit()) {
            *word_freq.entry(low).or_insert(0) += 1;
        }
    }

    let mut candidates: Vec<(usize, f64, String)> = Vec::new();
    for (idx, chunk) in text
        .split(['\n', '.', '!', '?'])
        .enumerate()
        .take(160)
    {
        let cleaned = chunk.split_whitespace().collect::<Vec<_>>().join(" ");
        let clen = cleaned.chars().count();
        if clen < 24 || clen > 220 || is_boilerplate_line(&cleaned) {
            continue;
        }
        let mut seen = std::collections::HashSet::new();
        let mut score = 0.0f64;
        for w in cleaned.split(|c: char| !c.is_alphanumeric()) {
            let low = w.to_lowercase();
            if low.chars().count() >= 4 && seen.insert(low.clone()) {
                score += (*word_freq.get(&low).unwrap_or(&1) as f64).ln_1p();
            }
        }
        // Slight preference for earlier lead sentences (title/abstract)
        let lead_bonus = if idx < 6 { 1.25 } else { 1.0 };
        candidates.push((idx, (score / (clen as f64).sqrt()) * lead_bonus, cleaned));
    }

    if candidates.is_empty() {
        return clean_snippet(text);
    }

    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut picked: Vec<(usize, String)> = candidates
        .into_iter()
        .take(2)
        .map(|(i, _, s)| (i, s))
        .collect();
    picked.sort_by_key(|(i, _)| *i);

    let joined = picked
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(". ");
    clean_snippet(&joined)
}

fn clean_snippet(text: &str) -> String {
    let mut out = String::with_capacity(240);
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else if !ch.is_control() {
            out.push(ch);
            prev_ws = false;
        }
        if out.chars().count() >= 200 {
            out.push('…');
            break;
        }
    }
    out.trim().to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn normalize_version_stem(filename: &str) -> String {
    // Strip extension
    let base = match filename.rfind('.') {
        Some(pos) if pos > 0 => &filename[..pos],
        _ => filename,
    };

    // Remove parenthesized suffixes like (1), (копия), (март 2021г.), (01.01.2000г.)
    let mut no_parens = String::with_capacity(base.len());
    let mut depth = 0i32;
    for ch in base.chars() {
        if ch == '(' || ch == '[' {
            depth += 1;
        } else if ch == ')' || ch == ']' {
            depth = (depth - 1).max(0);
        } else if depth == 0 {
            no_parens.push(ch);
        }
    }

    // Tokenize and drop trailing/inline version markers & date tokens
    let raw_tokens: Vec<String> = no_parens
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();

    let is_ver_token = |t: &str| -> bool {
        if matches!(
            t,
            "final"
                | "fin"
                | "финал"
                | "финальный"
                | "испр"
                | "исправ"
                | "правки"
                | "прав"
                | "new"
                | "нов"
                | "новый"
                | "old"
                | "стар"
                | "старый"
                | "copy"
                | "копия"
                | "draft"
                | "черновик"
                | "скан"
                | "scan"
                | "эцп"
                | "подписан"
                | "ред"
                | "изм"
                | "версия"
                | "вер"
                | "rev"
                | "ver"
                | "v"
        ) {
            return true;
        }
        // v1, v2, ver3, rev2, изм1, рр5, рр6, r1
        let chars: Vec<char> = t.chars().collect();
        if chars.len() >= 2 && chars.len() <= 5 {
            if let Some(first_digit) = chars.iter().position(|c| c.is_ascii_digit()) {
                if first_digit > 0 && chars[first_digit..].iter().all(|c| c.is_ascii_digit()) {
                    let prefix: String = chars[..first_digit].iter().collect();
                    if matches!(prefix.as_str(), "v" | "ver" | "rev" | "r" | "изм" | "и" | "рр" | "ред" | "корр") {
                        return true;
                    }
                }
            }
        }
        // Pure 4-digit year (2018..2030) or 8-digit date (20240503)
        if t.chars().all(|c| c.is_ascii_digit()) && (t.len() == 8 || (t.len() == 4 && t.starts_with("20"))) {
            return true;
        }
        false
    };

    let mut kept: Vec<String> = raw_tokens
        .into_iter()
        .filter(|t| !is_ver_token(t))
        .collect();
    // Drop trailing standalone small numbers like "_1", "_2", "_01"
    while kept.len() > 2 && kept.last().is_some_and(|t| t.len() <= 2 && t.chars().all(|c| c.is_ascii_digit())) {
        kept.pop();
    }
    kept.join("_")
}

pub(crate) fn extract_file_text(
    id: i64,
    path: &Path,
    ext: &str,
    readers: crate::DocumentReaders,
) -> TextBatchItem {
    extract_text(id, path, ext, readers, crate::FormatReadPurpose::Index)
}

pub(crate) fn extract_original_text(
    id: i64,
    path: &Path,
    ext: &str,
    readers: crate::DocumentReaders,
    question: &str,
) -> TextBatchItem {
    extract_text(id, path, ext, readers, crate::FormatReadPurpose::Original(question))
}

pub(crate) fn extract_original_pdf_pages(
    id: i64, path: &Path, readers: crate::DocumentReaders, pages: &[u32], source_sha256: &str,
) -> TextBatchItem {
    extract_text(id, path, "pdf", readers, crate::FormatReadPurpose::PdfPages { pages, source_sha256 })
}

pub(crate) fn extract_archive(
    id: i64, path: &Path, readers: crate::DocumentReaders, scratch: &Path, selection: Option<(&[u32], &str)>,
) -> TextBatchItem {
    extract_text(id, path, "zip", readers, crate::FormatReadPurpose::Archive { scratch, selection })
}

pub(crate) fn extract_archive_member(path: &Path, ext: &str, readers: crate::DocumentReaders) -> TextBatchItem {
    extract_text(0, path, ext, readers, crate::FormatReadPurpose::ArchiveMember)
}

fn extract_native_file(
    file: &PendingFile,
    readers: crate::DocumentReaders,
    last_duplicate: &mut Option<(String, TextBatchItem)>,
) -> (TextBatchItem, bool) {
    let path = Path::new(&file.path);
    let Some(hash) = &file.dwg_duplicate_hash else {
        return (extract_file_text(file.id, path, &file.ext, readers), false);
    };
    // Equal-size, equal-hash DWG copies are consecutive, including across batch boundaries.
    if let Some((cached_hash, cached)) = last_duplicate {
        if cached_hash == hash && sha256_file(path).as_ref() == Some(hash) {
            return (TextBatchItem { id: file.id, ..cached.clone() }, true);
        }
    }
    let item = extract_file_text(file.id, path, &file.ext, readers);
    if item.status == "indexed" && sha256_file(path).as_ref() == Some(hash) {
        *last_duplicate = Some((hash.clone(), item.clone()));
    }
    (item, false)
}

fn extract_text(
    id: i64,
    path: &Path,
    ext: &str,
    readers: crate::DocumentReaders,
    purpose: crate::FormatReadPurpose<'_>,
) -> TextBatchItem {
    let extracted = std::panic::catch_unwind(|| {
        if let crate::FormatReadPurpose::Archive { scratch, selection } = purpose {
            return crate::archive::read(path, scratch, readers, selection).map_err(|_| ());
        }
        if let Some(read) = readers.format_worker(ext) {
            return read(path, purpose);
        }
        if ext == "pdf" {
            if let Some(read) = readers.pdf {
                return read(path, purpose);
            }
        }
        // A structured reader supplies both views on a normal index pass.
        // Preserve the plain-text catalog for files outside its supported shape.
        let decoded = crate::model::is_publication(ext) || ext == "eml";
        if decoded || matches!(purpose, crate::FormatReadPurpose::Index | crate::FormatReadPurpose::ArchiveMember) {
            if let Some(read) = readers.office_reader(ext) {
                if decoded { return read(path, purpose); }
                if let Ok(value) = read(path, purpose) {
                    if !value.text.trim().is_empty() {
                        return Ok(value);
                    }
                }
            }
        }
        let text = match ext {
            "dwg" => engineering::extract_dwg(path),
            "dxf" => engineering::extract_dxf(path),
            "ifc" => engineering::extract_ifc(path),
            "rvt" => engineering::extract_rvt(path),
            "docx" => extract_zip_xml_text(path, "word/document.xml"),
            "doc" => Err(()),
            "pptx" => extract_pptx_text(path),
            "xlsx" | "xlsm" | "xls" | "xlsb" | "ods" => extract_excel_text(path, ext),
            "pdf" => extract_pdf_text(path),
            _ => extract_plain_text(path),
        }?;
        let project_data = if matches!(purpose, crate::FormatReadPurpose::Index) && matches!(ext, "txt" | "md") {
            readers.text_project_data.and_then(|read| read(&text))
        } else {
            None
        };
        Ok(crate::FormatText { text, ocr: false, pdf: None, archive: None, publication: None, engineering_coverage: None, engineering_excerpt: None, project_data })
    })
    .unwrap_or(Err(()));

    match extracted {
        Ok(crate::FormatText { text, ocr, pdf, archive, publication, engineering_coverage, engineering_excerpt, project_data }) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                TextBatchItem {
                    id,
                    status: "empty",
                    content: String::new(),
                    preview: String::new(),
                    pdf,
                    archive,
                    publication,
                    engineering_coverage,
                    project_data,
                    engineering_excerpt,
                }
            } else {
                let capped = if pdf.is_some() || archive.is_some() || publication.is_some() {
                    text
                } else if ext == "pdf" && readers.pdf.is_some()
                    || readers.engineering(ext).is_some()
                {
                    // The native worker already bounds the UTF-8 projection.
                    trimmed.to_owned()
                } else {
                    truncate_chars(trimmed, 80_000)
                };
                let preview = build_smart_summary(ext, &capped);
                let status = if archive.as_ref().is_some_and(|read| read.indexed_texts == 0) {
                    "archive_names"
                } else if ocr {
                    "ocr"
                } else {
                    "indexed"
                };
                TextBatchItem {
                    id,
                    status,
                    content: capped,
                    preview,
                    pdf,
                    archive,
                    publication,
                    engineering_coverage,
                    project_data,
                    engineering_excerpt,
                }
            }
        }
        Err(_) => TextBatchItem {
            id,
            status: "error",
            content: String::new(),
            preview: String::new(),
            pdf: None,
            archive: None,
            publication: None,
            engineering_coverage: None,
            project_data: None,
            engineering_excerpt: None,
        },
    }
}

fn extract_plain_text(path: &Path) -> Result<String, ()> {
    let mut file = File::open(path).map_err(|_| ())?;
    let mut buf = vec![0u8; 256 * 1024];
    let n = file.read(&mut buf).map_err(|_| ())?;
    buf.truncate(n);
    if buf.iter().take(4096).filter(|&&b| b == 0).count() > 2 {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_xml_text_nodes(xml: &str) -> String {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(s);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
        if out.len() > 160_000 {
            break;
        }
    }
    out
}

fn extract_zip_xml_text(path: &Path, inner: &str) -> Result<String, ()> {
    let file = File::open(path).map_err(|_| ())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| ())?;
    let mut entry = archive.by_name(inner).map_err(|_| ())?;
    let mut xml = String::new();
    entry.read_to_string(&mut xml).map_err(|_| ())?;
    Ok(extract_xml_text_nodes(&xml))
}

fn extract_pptx_text(path: &Path) -> Result<String, ()> {
    let file = File::open(path).map_err(|_| ())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|_| ())?;
    let mut slide_names: Vec<String> = (0..archive.len())
        .filter_map(|i| {
            let name = archive.by_index(i).ok()?.name().ok()?.to_string();
            if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    slide_names.sort();

    let mut out = String::new();
    for sname in slide_names.into_iter().take(120) {
        if let Ok(mut entry) = archive.by_name(&sname) {
            let mut xml = String::new();
            if entry.read_to_string(&mut xml).is_ok() {
                let txt = extract_xml_text_nodes(&xml);
                if !txt.is_empty() {
                    out.push_str(&txt);
                    out.push('\n');
                }
            }
        }
        if out.len() > 160_000 {
            break;
        }
    }
    Ok(out)
}

fn extract_excel_text(path: &Path, ext: &str) -> Result<String, ()> {
    let mut workbook = match open_workbook_auto(path) {
        Ok(workbook) => workbook,
        // Some XLS files contain an OOXML workbook. Calamine's path-based
        // detection selects the legacy reader solely from the extension.
        Err(_) if ext == "xls" => Sheets::Xlsx(open_workbook(path).map_err(|_| ())?),
        Err(_) => return Err(()),
    };
    let sheets = workbook.sheet_names().to_vec();
    let mut out = String::new();
    for name in sheets.into_iter().take(20) {
        out.push_str(&name);
        out.push('\n');
        if let Ok(range) = workbook.worksheet_range(&name) {
            for row in range.rows().take(400) {
                let mut row_has = false;
                for cell in row.iter().take(30) {
                    let s = cell.to_string();
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        if row_has {
                            out.push(' ');
                        }
                        out.push_str(trimmed);
                        row_has = true;
                    }
                }
                if row_has {
                    out.push('\n');
                }
                if out.len() > 160_000 {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

fn extract_pdf_text(path: &Path) -> Result<String, ()> {
    let doc = lopdf::Document::load(path).map_err(|_| ())?;
    let pages = doc.get_pages();
    let mut page_nums: Vec<u32> = pages.keys().copied().collect();
    page_nums.sort();
    let mut out = String::new();
    for pnum in page_nums.into_iter().take(50) {
        if let Ok(txt) = doc.extract_text(&[pnum]) {
            let trimmed = txt.trim();
            if !trimmed.is_empty() {
                out.push_str(trimmed);
                out.push('\n');
            }
        }
        if out.len() > 140_000 {
            break;
        }
    }
    Ok(out)
}


/// Build `(full_passage_for_embedder, short_excerpt_for_ui)` chunks for long documents
/// (`> 1,100` chars). Keeps the full ~900-char window for the embedding model (without
/// passing through preview truncation) and explicitly anchors the final window to the
/// end of the document so trailing facts are never missed.
pub(crate) fn build_long_doc_chunks(name: &str, content: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = content.chars().collect();
    let total_len = chars.len();
    if total_len <= 1100 {
        return Vec::new();
    }
    let window = 900usize;
    let first_start = 800usize;
    let last_start = total_len.saturating_sub(window).max(first_start);

    let mut starts: Vec<usize> = Vec::new();
    if last_start <= first_start {
        starts.push(first_start);
    } else {
        let span = last_start - first_start;
        let max_extra = ((span / window) + 2).clamp(2, 6);
        for k in 0..max_extra {
            let s = if k == max_extra - 1 {
                last_start
            } else {
                first_start + (span * k) / (max_extra - 1)
            };
            if starts.last().copied() != Some(s) {
                starts.push(s);
            }
        }
    }

    let mut out = Vec::with_capacity(starts.len());
    for s in starts {
        let e = (s + window).min(total_len);
        let raw: String = chars[s..e].iter().collect();
        let normalized: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.chars().count() >= 40 {
            let passage = format!("{name} — {normalized}");
            let excerpt = clean_snippet(&normalized);
            out.push((passage, excerpt));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_dwgs_share_extraction_but_keep_their_own_search_paths() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        fn saved_text(path: &Path, _: crate::FormatReadPurpose<'_>) -> Result<crate::FormatText, ()> {
            READS.fetch_add(1, Ordering::SeqCst);
            let text = std::fs::read_to_string(path).map_err(|_| ())?;
            Ok(crate::FormatText { text, ocr: false, pdf: None, archive: None, publication: None, engineering_coverage: None, engineering_excerpt: None, project_data: None })
        }

        let directory = std::env::temp_dir().join(format!("les-duplicate-dwg-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let mut conn = db::init_db(Path::new(":memory:")).unwrap();
        for (id, name) in [(1, "Север.dwg"), (2, "Юг.dwg"), (3, "Восток.dwg")] {
            let path = directory.join(name);
            std::fs::write(&path, "Сохранённая маркировка").unwrap();
            let path = path.to_string_lossy().into_owned();
            conn.execute("INSERT INTO files (id, path, rel_path, name, dir_rel, grove, ext, species,
                size, mtime, x, z, height, freshness, dup_count, hash)
                VALUES (?1, ?2, ?3, ?3, '', '', 'dwg', 'cad', 1, 0, 0, 0, 0, 0, 3, ?4)",
                rusqlite::params![id, path, name, sha256_file(Path::new(&path))]).unwrap();
        }
        let pending = db::load_pending_by_status(&conn, "pending").unwrap();
        let readers = crate::DocumentReaders { dwg: Some(saved_text), ..Default::default() };
        let mut last = None;
        let (first, original_reused) = extract_native_file(&pending[0], readers, &mut last);
        let (second, duplicate_reused) = extract_native_file(&pending[1], readers, &mut last);
        assert_eq!(READS.load(Ordering::SeqCst), 1);
        assert!(!original_reused);
        assert!(duplicate_reused);
        assert_eq!(first.content, second.content);
        std::fs::write(&pending[2].path, "Другая маркировка").unwrap();
        let (changed, changed_reused) = extract_native_file(&pending[2], readers, &mut last);
        assert_eq!(READS.load(Ordering::SeqCst), 2);
        assert!(!changed_reused);
        assert_eq!(changed.content, "Другая маркировка");
        db::update_text_batch(&mut conn, [&first, &second, &changed]).unwrap();
        let mut query = conn.prepare("SELECT rel_path FROM files_fts WHERE files_fts MATCH ?1 ORDER BY rowid").unwrap();
        let paths: Vec<String> = query.query_map(["content : маркировка"], |row| row.get(0)).unwrap()
            .collect::<Result<_, _>>().unwrap();
        assert_eq!(paths, ["Север.dwg", "Юг.dwg", "Восток.dwg"]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn engineering_readers_index_and_find_text_beyond_the_old_limit() {
        fn saved_text(_: &Path, _: crate::FormatReadPurpose<'_>) -> Result<crate::FormatText, ()> {
            Ok(crate::FormatText {
                pdf: None,
                archive: None,
                publication: None,
                text: format!("{}\nСохранённый тип элемента", "ж".repeat(100_000)),
                ocr: false,
                engineering_excerpt: None,
                engineering_coverage: Some(crate::EngineeringCoverage {
                    records_read: 10, records_indexed: 8, records_omitted: Some(5),
                    reader_reported_gaps: false, reader_stop: None, text_truncated: true,
                }),
                project_data: None,
            })
        }

        let readers = crate::DocumentReaders {
            dwg: Some(saved_text),
            rvt: Some(saved_text),
            ifc: Some(saved_text),
            ..Default::default()
        };
        let mut conn = db::init_db(Path::new(":memory:")).unwrap();
        conn.execute_batch("INSERT INTO files (id, path, rel_path, name, dir_rel, grove, ext, species,
            size, mtime, x, z, height, freshness)
            VALUES (1, '/fixture.dwg', 'fixture.dwg', 'fixture.dwg', '', '', 'dwg', 'cad', 1, 0, 0, 0, 0, 0)").unwrap();
        for ext in ["dwg", "rvt", "ifc"] {
            let item = extract_file_text(1, Path::new("fixture"), ext, readers);
            assert_eq!(item.status, "indexed");
            assert!(item.content.ends_with("Сохранённый тип элемента"));
            db::update_text_batch(&mut conn, [&item]).unwrap();
            let matched: i64 = conn.query_row(
                "SELECT rowid FROM files_fts WHERE files_fts MATCH '\"Сохранённый тип элемента\"'",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(matched, 1);
            let detail = db::load_file_detail(&conn, matched).unwrap().unwrap();
            assert!(!detail.text_preview.contains("Сохранённый тип элемента"));
            let coverage = detail.engineering_coverage.unwrap();
            assert_eq!(coverage.records_indexed, 8);
            assert_eq!(coverage.records_omitted, Some(5));
            assert!(coverage.text_truncated);
        }
    }

    #[test]
    fn long_doc_chunks_preserve_full_900_chars_and_tail_markers() {
        let mut buf: Vec<char> = "a ".repeat(5000).chars().collect(); // 10,000 chars
        let m1: Vec<char> = "MARKER_1200".chars().collect();
        for (i, ch) in m1.iter().enumerate() {
            buf[1200 + i] = *ch;
        }
        let m2: Vec<char> = "MARKER_9980".chars().collect();
        let tail_pos = buf.len() - m2.len() - 5;
        for (i, ch) in m2.iter().enumerate() {
            buf[tail_pos + i] = *ch;
        }
        let content: String = buf.into_iter().collect();
        let chunks = build_long_doc_chunks("Отчёт.pdf", &content);
        assert!(chunks.len() >= 2 && chunks.len() <= 6);
        // Model passage must NOT be truncated to 200 chars by clean_snippet!
        assert!(chunks.iter().all(|(passage, _)| passage.chars().count() > 700));
        // Both early-mid marker (1200) and end-of-document marker (9980) must survive.
        assert!(chunks.iter().any(|(passage, _)| passage.contains("MARKER_1200")));
        assert!(chunks.iter().any(|(passage, _)| passage.contains("MARKER_9980")));
        // UI excerpt remains compact.
        assert!(chunks.iter().all(|(_, excerpt)| excerpt.chars().count() <= 220));
    }
}
