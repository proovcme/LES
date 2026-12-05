use std::collections::{HashMap, HashSet};

use crate::model::GroveInfo;
use crate::neural::dot_i8;

pub const VEC_DIM: usize = 192;

pub struct NeuralIndex {
    entries: Vec<(i64, Vec<i8>)>,
    id_to_pos: HashMap<i64, usize>,
    /// Additional mid/tail passage chunks for long documents so facts past the
    /// first 900 chars are still semantically searchable: `(file_id, vec, excerpt)`.
    chunk_entries: Vec<(i64, Vec<i8>, String)>,
}

impl NeuralIndex {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            id_to_pos: HashMap::new(),
            chunk_entries: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.id_to_pos.clear();
        self.chunk_entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|(_, v)| v.len() as u64).sum()
    }

    pub fn upsert(&mut self, id: i64, vec: Vec<i8>) {
        if let Some(&pos) = self.id_to_pos.get(&id) {
            self.entries[pos].1 = vec;
        } else {
            let pos = self.entries.len();
            self.entries.push((id, vec));
            self.id_to_pos.insert(id, pos);
        }
    }

    pub fn add_chunk(&mut self, id: i64, vec: Vec<i8>, excerpt: String) {
        self.chunk_entries.push((id, vec, excerpt));
    }

    pub fn search(
        &self,
        query_vec: &[i8],
        allowed: Option<&HashSet<i64>>,
        top_k: usize,
        min_sim: f32,
    ) -> Vec<(i64, f32, Option<String>)> {
        let mut best: HashMap<i64, (f32, Option<String>)> = HashMap::new();
        for &(id, ref v) in &self.entries {
            if let Some(set) = allowed {
                if !set.contains(&id) {
                    continue;
                }
            }
            let sim = dot_i8(query_vec, v);
            if sim >= min_sim {
                best.insert(id, (sim, None));
            }
        }
        for &(id, ref v, ref excerpt) in &self.chunk_entries {
            if let Some(set) = allowed {
                if !set.contains(&id) {
                    continue;
                }
            }
            let sim = dot_i8(query_vec, v);
            if sim >= min_sim {
                match best.get_mut(&id) {
                    Some(entry) if sim > entry.0 => {
                        *entry = (sim, Some(excerpt.clone()));
                    }
                    None => {
                        best.insert(id, (sim, Some(excerpt.clone())));
                    }
                    _ => {}
                }
            }
        }
        let mut scored: Vec<(i64, f32, Option<String>)> = best
            .into_iter()
            .map(|(id, (sim, ex))| (id, sim, ex))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(top_k);
        scored
    }

    pub fn snapshot_f32(&self) -> HashMap<i64, Vec<f32>> {
        self.entries
            .iter()
            .map(|(id, v)| (*id, v.iter().map(|&b| (b as f32) / 127.0).collect()))
            .collect()
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 14695981039346656037;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

fn add_feature(vec: &mut [f32; VEC_DIM], key: &str, weight: f32) {
    let h = fnv1a(key.as_bytes());
    let idx1 = (h as usize) % VEC_DIM;
    let sign1 = if (h >> 63) == 0 { 1.0 } else { -1.0 };
    vec[idx1] += sign1 * weight;

    let idx2 = ((h >> 17) as usize) % VEC_DIM;
    let sign2 = if ((h >> 62) & 1) == 0 { 1.0 } else { -1.0 };
    vec[idx2] += sign2 * weight * 0.5;
}

fn add_tokens(vec: &mut [f32; VEC_DIM], text: &str, weight: f32, max_words: usize) {
    let mut counts: HashMap<String, u32> = HashMap::new();
    let mut n = 0usize;
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_lowercase();
        let char_len = lower.chars().count();
        if char_len < 2 || char_len > 40 {
            continue;
        }
        *counts.entry(lower).or_insert(0) += 1;
        n += 1;
        if n >= max_words {
            break;
        }
    }

    for (word, tf) in counts {
        let w = weight * (1.0 + (tf as f32).ln());
        add_feature(vec, &word, w);

        // Character 3-grams and 4-grams for Russian/English morphological & fuzzy similarity
        let chars: Vec<char> = word.chars().collect();
        if chars.len() >= 3 {
            for win in chars.windows(3) {
                let g: String = win.iter().collect();
                add_feature(vec, &g, w * 0.55);
            }
        }
        if chars.len() >= 5 {
            for win in chars.windows(4) {
                let g: String = win.iter().collect();
                add_feature(vec, &g, w * 0.45);
            }
        }
    }
}

pub fn normalize(v: &mut [f32; VEC_DIM]) {
    let mut norm_sq = 0.0f32;
    for &x in v.iter() {
        norm_sq += x * x;
    }
    if norm_sq > 1e-12 {
        let inv = 1.0 / norm_sq.sqrt();
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

pub fn dot(a: &[f32; VEC_DIM], b: &[f32; VEC_DIM]) -> f32 {
    let mut s = 0.0f32;
    for i in 0..VEC_DIM {
        s += a[i] * b[i];
    }
    s
}

pub fn embed_document(
    name: &str,
    rel_path: &str,
    grove: &str,
    species: &str,
    content: &str,
) -> [f32; VEC_DIM] {
    let mut v = [0.0f32; VEC_DIM];
    add_tokens(&mut v, name, 2.8, 32);
    add_tokens(&mut v, grove, 1.3, 16);
    add_tokens(&mut v, rel_path, 1.0, 48);
    if !content.is_empty() {
        add_tokens(&mut v, content, 1.9, 600);
    }
    add_feature(&mut v, &format!("__sp_{species}"), 0.7);
    normalize(&mut v);
    v
}

pub fn embed_query(query: &str) -> [f32; VEC_DIM] {
    let mut v = [0.0f32; VEC_DIM];
    add_tokens(&mut v, query, 3.0, 32);
    normalize(&mut v);
    v
}

pub struct VectorIndex {
    entries: Vec<(i64, [f32; VEC_DIM])>,
    id_to_pos: HashMap<i64, usize>,
}

impl VectorIndex {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            id_to_pos: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.id_to_pos.clear();
    }

    pub fn upsert(&mut self, id: i64, vec: [f32; VEC_DIM]) {
        if let Some(&pos) = self.id_to_pos.get(&id) {
            self.entries[pos].1 = vec;
        } else {
            let pos = self.entries.len();
            self.entries.push((id, vec));
            self.id_to_pos.insert(id, pos);
        }
    }

    pub fn search(
        &self,
        query_vec: &[f32; VEC_DIM],
        allowed: Option<&HashSet<i64>>,
        top_k: usize,
        min_sim: f32,
    ) -> Vec<(i64, f32)> {
        let mut scored: Vec<(i64, f32)> = Vec::with_capacity(top_k * 2);
        for &(id, ref v) in &self.entries {
            if let Some(set) = allowed {
                if !set.contains(&id) {
                    continue;
                }
            }
            let sim = dot(query_vec, v);
            if sim >= min_sim {
                scored.push((id, sim));
            }
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(top_k);
        scored
    }

    pub fn snapshot(&self) -> Vec<(i64, [f32; VEC_DIM])> {
        self.entries.clone()
    }
}

const STOP_WORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "this", "that", "file", "copy", "new", "img", "png",
    "jpg", "pdf", "doc", "docx", "xlsx", "pptx", "dwg", "txt", "raw", "final", "версия", "копия",
    "файл", "документ", "папка", "новый", "для", "или", "при", "как", "что", "это", "все",
    "снимок", "экрана", "screenshot", "screen", "shot",
];

fn extract_topic_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let lower = raw.to_lowercase();
        let len = lower.chars().count();
        if len < 3 || len > 24 {
            continue;
        }
        if lower.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if STOP_WORDS.contains(&lower.as_str()) {
            continue;
        }
        out.push(lower);
    }
    out
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

/// Computes semantic clusters (K-Means on 192-dim vectors), auto-names each semantic clearing,
/// and returns `(id -> (sx, sz), semantic_groves)`.
pub fn compute_semantic_layout(
    docs: &[(i64, String, u64, [f32; VEC_DIM])],
) -> (HashMap<i64, (f64, f64)>, Vec<GroveInfo>) {
    let n = docs.len();
    if n == 0 {
        return (HashMap::new(), Vec::new());
    }

    let k = ((n as f64 / 220.0).sqrt().round() as usize).clamp(5, 14).min(n);

    // Deterministic spread initialization (farthest-first heuristic on a subsample)
    let mut centroids: Vec<[f32; VEC_DIM]> = Vec::with_capacity(k);
    centroids.push(docs[0].3);
    let step = (n / 300).max(1);
    while centroids.len() < k {
        let mut best_idx = 0usize;
        let mut best_min_sim = f32::INFINITY;
        for i in (0..n).step_by(step) {
            let v = &docs[i].3;
            let mut max_sim = f32::NEG_INFINITY;
            for c in &centroids {
                let s = dot(v, c);
                if s > max_sim {
                    max_sim = s;
                }
            }
            if max_sim < best_min_sim {
                best_min_sim = max_sim;
                best_idx = i;
            }
        }
        centroids.push(docs[best_idx].3);
    }

    let mut assign = vec![0usize; n];
    for _iter in 0..10 {
        let mut sums = vec![[0.0f32; VEC_DIM]; k];
        let mut counts = vec![0usize; k];

        for (i, d) in docs.iter().enumerate() {
            let mut best_c = 0;
            let mut best_s = f32::NEG_INFINITY;
            for (ci, c) in centroids.iter().enumerate() {
                let s = dot(&d.3, c);
                if s > best_s {
                    best_s = s;
                    best_c = ci;
                }
            }
            assign[i] = best_c;
            counts[best_c] += 1;
            for dim in 0..VEC_DIM {
                sums[best_c][dim] += d.3[dim];
            }
        }

        for ci in 0..k {
            if counts[ci] > 0 {
                let mut c = sums[ci];
                normalize(&mut c);
                centroids[ci] = c;
            }
        }
    }

    // Group doc indices per cluster & compute distinctive TF-IDF labels
    let mut clusters: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (i, &c) in assign.iter().enumerate() {
        clusters[c].push(i);
    }

    let mut global_df: HashMap<String, usize> = HashMap::new();
    let mut cluster_tf: Vec<HashMap<String, usize>> = vec![HashMap::new(); k];
    for (ci, idxs) in clusters.iter().enumerate() {
        let mut seen_in_cluster: HashSet<String> = HashSet::new();
        for &di in idxs {
            let mut seen_doc: HashSet<String> = HashSet::new();
            for w in extract_topic_words(&docs[di].1) {
                if seen_doc.insert(w.clone()) {
                    *cluster_tf[ci].entry(w.clone()).or_insert(0) += 1;
                    seen_in_cluster.insert(w);
                }
            }
        }
        for w in seen_in_cluster {
            *global_df.entry(w).or_insert(0) += 1;
        }
    }

    let mut sem_groves: Vec<(usize, GroveInfo)> = Vec::new();
    for (ci, idxs) in clusters.iter().enumerate() {
        if idxs.is_empty() {
            continue;
        }
        let mut word_scores: Vec<(String, f64)> = cluster_tf[ci]
            .iter()
            .map(|(w, &tf)| {
                let df = *global_df.get(w).unwrap_or(&1) as f64;
                let idf = ((k as f64 + 1.0) / (df + 0.5)).ln() + 0.4;
                (w.clone(), (tf as f64) * idf)
            })
            .collect();
        word_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let top_words: Vec<String> = word_scores
            .into_iter()
            .take(2)
            .map(|(w, _)| capitalize_first(&w))
            .collect();
        let label = if top_words.is_empty() {
            format!("Поляна #{}", ci + 1)
        } else {
            top_words.join(" · ")
        };
        let total_size: u64 = idxs.iter().map(|&i| docs[i].2).sum();
        sem_groves.push((
            ci,
            GroveInfo {
                id: format!("sem_{ci}"),
                label,
                count: idxs.len(),
                total_size,
                x: 0.0,
                z: 0.0,
                radius: (8.0 + (idxs.len() as f64).sqrt() * 2.4).clamp(10.0, 95.0),
            },
        ));
    }

    // Sort by size and arrange clearings cleanly
    sem_groves.sort_by(|a, b| b.1.count.cmp(&a.1.count));
    let golden_angle: f64 = 2.399963229728653;
    for (i, (_, g)) in sem_groves.iter_mut().enumerate() {
        if i == 0 {
            g.x = 0.0;
            g.z = 0.0;
        } else {
            let angle = (i as f64) * golden_angle;
            let dist = 26.0 + (i as f64).sqrt() * 38.0;
            g.x = angle.cos() * dist;
            g.z = angle.sin() * dist;
        }
    }

    let padding = 16.0;
    for _ in 0..80 {
        let mut moved = false;
        for i in 0..sem_groves.len() {
            for j in (i + 1)..sem_groves.len() {
                let dx = sem_groves[j].1.x - sem_groves[i].1.x;
                let dz = sem_groves[j].1.z - sem_groves[i].1.z;
                let dist = (dx * dx + dz * dz).sqrt().max(0.01);
                let min_dist = sem_groves[i].1.radius + sem_groves[j].1.radius + padding;
                if dist < min_dist {
                    let push = (min_dist - dist) * 0.52;
                    let nx = dx / dist;
                    let nz = dz / dist;
                    if i == 0 {
                        sem_groves[j].1.x += nx * push * 2.0;
                        sem_groves[j].1.z += nz * push * 2.0;
                    } else {
                        sem_groves[i].1.x -= nx * push;
                        sem_groves[i].1.z -= nz * push;
                        sem_groves[j].1.x += nx * push;
                        sem_groves[j].1.z += nz * push;
                    }
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }

    // Place trees inside each semantic clearing ordered by similarity to centroid (closest near center!)
    let mut coords: HashMap<i64, (f64, f64)> = HashMap::with_capacity(n);
    for (ci, g) in &sem_groves {
        let mut idxs = clusters[*ci].clone();
        let centroid = &centroids[*ci];
        idxs.sort_by(|&a, &b| {
            let sa = dot(&docs[a].3, centroid);
            let sb = dot(&docs[b].3, centroid);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        let count = idxs.len().max(1) as f64;
        for (local_i, &di) in idxs.iter().enumerate() {
            let angle = (local_i as f64) * golden_angle;
            let r_norm = (((local_i as f64) + 0.5) / count).sqrt();
            let r = r_norm.clamp(0.02, 0.96) * (g.radius - 2.0);
            coords.insert(docs[di].0, (g.x + angle.cos() * r, g.z + angle.sin() * r));
        }
    }

    let groves_out = sem_groves.into_iter().map(|(_, g)| g).collect();
    (coords, groves_out)
}

fn dot_slice(a: &[f32], b: &[f32]) -> f32 {
    let mut s = 0.0f32;
    for i in 0..a.len().min(b.len()) {
        s += a[i] * b[i];
    }
    s
}

fn normalize_slice(v: &mut [f32]) {
    let mut nsq = 0.0f32;
    for &x in v.iter() {
        nsq += x * x;
    }
    if nsq > 1e-12 {
        let inv = 1.0 / nsq.sqrt();
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

/// K-Means semantic clearings on arbitrary-dimension neural vectors (e.g. 768-dim multilingual-e5-base).
pub fn compute_semantic_layout_dyn(
    docs: &[(i64, String, u64, Vec<f32>)],
) -> (HashMap<i64, (f64, f64)>, Vec<GroveInfo>, Vec<(String, Vec<String>)>) {
    let n = docs.len();
    if n == 0 {
        return (HashMap::new(), Vec::new(), Vec::new());
    }
    let dim = docs[0].3.len();
    let k = ((n as f64 / 220.0).sqrt().round() as usize).clamp(5, 14).min(n);

    let mut centroids: Vec<Vec<f32>> = Vec::with_capacity(k);
    centroids.push(docs[0].3.clone());
    let step = (n / 300).max(1);
    while centroids.len() < k {
        let mut best_idx = 0usize;
        let mut best_min_sim = f32::INFINITY;
        for i in (0..n).step_by(step) {
            let v = &docs[i].3;
            let mut max_sim = f32::NEG_INFINITY;
            for c in &centroids {
                let s = dot_slice(v, c);
                if s > max_sim {
                    max_sim = s;
                }
            }
            if max_sim < best_min_sim {
                best_min_sim = max_sim;
                best_idx = i;
            }
        }
        centroids.push(docs[best_idx].3.clone());
    }

    let mut assign = vec![0usize; n];
    for _iter in 0..12 {
        let mut sums = vec![vec![0.0f32; dim]; k];
        let mut counts = vec![0usize; k];
        for (i, d) in docs.iter().enumerate() {
            let mut best_c = 0;
            let mut best_s = f32::NEG_INFINITY;
            for (ci, c) in centroids.iter().enumerate() {
                let s = dot_slice(&d.3, c);
                if s > best_s {
                    best_s = s;
                    best_c = ci;
                }
            }
            assign[i] = best_c;
            counts[best_c] += 1;
            for j in 0..dim {
                sums[best_c][j] += d.3[j];
            }
        }
        for ci in 0..k {
            if counts[ci] > 0 {
                normalize_slice(&mut sums[ci]);
                centroids[ci] = sums[ci].clone();
            }
        }
    }

    let mut clusters: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (i, &c) in assign.iter().enumerate() {
        clusters[c].push(i);
    }

    let mut global_df: HashMap<String, usize> = HashMap::new();
    let mut cluster_tf: Vec<HashMap<String, usize>> = vec![HashMap::new(); k];
    for (ci, idxs) in clusters.iter().enumerate() {
        let mut seen_in_cluster: HashSet<String> = HashSet::new();
        for &di in idxs {
            let mut seen_doc: HashSet<String> = HashSet::new();
            for w in extract_topic_words(&docs[di].1) {
                if seen_doc.insert(w.clone()) {
                    *cluster_tf[ci].entry(w.clone()).or_insert(0) += 1;
                    seen_in_cluster.insert(w);
                }
            }
        }
        for w in seen_in_cluster {
            *global_df.entry(w).or_insert(0) += 1;
        }
    }

    let mut sem_groves: Vec<(usize, GroveInfo)> = Vec::new();
    for (ci, idxs) in clusters.iter().enumerate() {
        if idxs.is_empty() {
            continue;
        }
        let mut word_scores: Vec<(String, f64)> = cluster_tf[ci]
            .iter()
            .map(|(w, &tf)| {
                let df = *global_df.get(w).unwrap_or(&1) as f64;
                let idf = ((k as f64 + 1.0) / (df + 0.5)).ln() + 0.4;
                (w.clone(), (tf as f64) * idf)
            })
            .collect();
        word_scores.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let top_words: Vec<String> = word_scores
            .into_iter()
            .take(2)
            .map(|(w, _)| capitalize_first(&w))
            .collect();
        let label = if top_words.is_empty() {
            format!("Поляна #{}", ci + 1)
        } else {
            top_words.join(" · ")
        };
        let total_size: u64 = idxs.iter().map(|&i| docs[i].2).sum();
        sem_groves.push((
            ci,
            GroveInfo {
                id: format!("sem_{ci}"),
                label,
                count: idxs.len(),
                total_size,
                x: 0.0,
                z: 0.0,
                radius: (8.0 + (idxs.len() as f64).sqrt() * 2.4).clamp(10.0, 95.0),
            },
        ));
    }

    sem_groves.sort_by(|a, b| b.1.count.cmp(&a.1.count));
    let golden_angle: f64 = 2.399963229728653;
    for (i, (_, g)) in sem_groves.iter_mut().enumerate() {
        if i == 0 {
            g.x = 0.0;
            g.z = 0.0;
        } else {
            let angle = (i as f64) * golden_angle;
            let dist = 26.0 + (i as f64).sqrt() * 38.0;
            g.x = angle.cos() * dist;
            g.z = angle.sin() * dist;
        }
    }

    let padding = 16.0;
    for _ in 0..80 {
        let mut moved = false;
        for i in 0..sem_groves.len() {
            for j in (i + 1)..sem_groves.len() {
                let dx = sem_groves[j].1.x - sem_groves[i].1.x;
                let dz = sem_groves[j].1.z - sem_groves[i].1.z;
                let dist = (dx * dx + dz * dz).sqrt().max(0.01);
                let min_dist = sem_groves[i].1.radius + sem_groves[j].1.radius + padding;
                if dist < min_dist {
                    let push = (min_dist - dist) * 0.52;
                    let nx = dx / dist;
                    let nz = dz / dist;
                    if i == 0 {
                        sem_groves[j].1.x += nx * push * 2.0;
                        sem_groves[j].1.z += nz * push * 2.0;
                    } else {
                        sem_groves[i].1.x -= nx * push;
                        sem_groves[i].1.z -= nz * push;
                        sem_groves[j].1.x += nx * push;
                        sem_groves[j].1.z += nz * push;
                    }
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }

    let mut coords: HashMap<i64, (f64, f64)> = HashMap::with_capacity(n);
    let mut cluster_samples: Vec<(String, Vec<String>)> = Vec::with_capacity(sem_groves.len());
    for (ci, g) in &sem_groves {
        let mut idxs = clusters[*ci].clone();
        let centroid = &centroids[*ci];
        idxs.sort_by(|&a, &b| {
            let sa = dot_slice(&docs[a].3, centroid);
            let sb = dot_slice(&docs[b].3, centroid);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        let samples: Vec<String> = idxs
            .iter()
            .take(10)
            .map(|&di| docs[di].1.chars().take(120).collect())
            .collect();
        cluster_samples.push((g.id.clone(), samples));

        let count = idxs.len().max(1) as f64;
        for (local_i, &di) in idxs.iter().enumerate() {
            let angle = (local_i as f64) * golden_angle;
            let r_norm = (((local_i as f64) + 0.5) / count).sqrt();
            let r = r_norm.clamp(0.02, 0.96) * (g.radius - 2.0);
            coords.insert(docs[di].0, (g.x + angle.cos() * r, g.z + angle.sin() * r));
        }
    }

    (coords, sem_groves.into_iter().map(|(_, g)| g).collect(), cluster_samples)
}
