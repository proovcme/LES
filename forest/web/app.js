import { ThicketView, SPECIES_STYLE } from './thicket.js';
import { FirstPersonForest } from './forest3d.js';

const embedded = location.pathname.startsWith('/folders/');
const searchLink = new URLSearchParams(location.search);
if (embedded) {
  document.body.classList.add('native-folder');
  document.getElementById('insp-ask-chat').addEventListener('click', () => {
    if (state.selectedFile) sessionStorage.setItem('les.folder.attachment', String(state.selectedFile.id));
  });
  document.getElementById('insp-ask-section').querySelector('h3').textContent = 'Найти цитату';
  document.getElementById('insp-ask-submit').textContent = 'Найти';
}
const state = {
  mode: 'table', // 'table' | 'thicket' | 'fpv'
  layoutMode: 'folders', // 'folders' | 'semantic'
  groupBy: 'none', // 'none' | 'semantic' | 'grove' | 'versions' | 'species'
  query: '',
  species: '',
  grove: '',
  subfolder: '',
  topic: '',
  manualTopic: '',
  onlyDups: false,
  onlyVersions: false,
  minSize: 0,
  dateFilter: 'all',
  sortBy: 'mtime', // 'name' | 'grove' | 'size' | 'mtime'
  userSort: false,
  sortDir: 'desc', // 'asc' | 'desc'
  selectedId: null,
  selectedFile: null,
  forestLoaded: false,
  forest: null,
  hits: [],
};

const els = {
  rootSelect: document.getElementById('root-select'),
  searchInput: document.getElementById('search-input'),
  searchMeta: document.getElementById('search-meta'),
  statusPill: document.getElementById('status-pill'),
  statusText: document.getElementById('status-text'),
  speciesPills: document.getElementById('species-pills'),
  groupSelect: document.getElementById('group-select'),
  sizeFilter: document.getElementById('size-filter'),
  dateFilter: document.getElementById('date-filter'),
  groveSelect: document.getElementById('grove-select'),
  verToggle: document.getElementById('ver-toggle'),
  dupToggle: document.getElementById('dup-toggle'),
  dupBadge: document.getElementById('dup-badge'),
  tableBody: document.getElementById('table-body'),
  tableEmpty: document.getElementById('table-empty'),
  modeBtns: Array.from(document.querySelectorAll('.mode-btn')),
  layoutBtns: Array.from(document.querySelectorAll('.layout-btn')),
  views: {
    table: document.getElementById('view-table'),
    thicket: document.getElementById('view-thicket'),
    fpv: document.getElementById('view-fpv'),
  },
  inspector: document.getElementById('inspector'),
  inspClose: document.getElementById('insp-close'),
  inspSpecies: document.getElementById('insp-species'),
  inspName: document.getElementById('insp-name'),
  inspPath: document.getElementById('insp-path'),
  inspMeta: document.getElementById('insp-meta'),
  inspCoverageBox: document.getElementById('insp-coverage-box'),
  inspCoverage: document.getElementById('insp-coverage'),
  inspSummaryBox: document.getElementById('insp-summary-box'),
  inspSummary: document.getElementById('insp-summary'),
  inspAiSummary: document.getElementById('insp-ai-summary'),
  inspMedia: document.getElementById('insp-media'),
  inspTextSec: document.getElementById('insp-text-section'),
  inspTextTitle: document.getElementById('insp-text-title'),
  inspText: document.getElementById('insp-text'),
  inspVersionsSec: document.getElementById('insp-versions-section'),
  inspVersionsCount: document.getElementById('insp-versions-count'),
  inspVersions: document.getElementById('insp-versions'),
  inspDupsSec: document.getElementById('insp-dups-section'),
  inspDupsCount: document.getElementById('insp-dups-count'),
  inspDups: document.getElementById('insp-dups'),
  inspNeighborsSec: document.getElementById('insp-neighbors-section'),
  inspNeighbors: document.getElementById('insp-neighbors'),
  inspReveal: document.getElementById('insp-reveal'),
  inspOpen: document.getElementById('insp-open'),
  inspGotoThicket: document.getElementById('insp-goto-thicket'),
  inspGoto3d: document.getElementById('insp-goto-3d'),
};

const thicket = new ThicketView(
  document.getElementById('thicket-canvas'),
  document.getElementById('thicket-tooltip'),
  {
    onSelect: (id) => selectFile(id),
    onEnter3D: (tree) => {
      switchMode('fpv');
      selectFile(tree.id);
      setTimeout(() => fpv.flyToTree(tree), 120);
    },
  }
);

const fpv = new FirstPersonForest(
  document.getElementById('fpv-container'),
  document.getElementById('fpv-location'),
  document.getElementById('fpv-hover'),
  document.getElementById('fpv-minimap'),
  {
    onSelect: (id) => selectFile(id),
  }
);

function fmtBytes(b) {
  if (!b) return '0 Б';
  const u = ['Б', 'КБ', 'МБ', 'ГБ', 'ТБ'];
  const i = Math.min(Math.floor(Math.log(b) / Math.log(1024)), u.length - 1);
  return `${(b / 1024 ** i).toFixed(i === 0 ? 0 : 1)} ${u[i]}`;
}

function fmtDate(ts) {
  if (!ts) return '—';
  const d = new Date(ts * 1000);
  return d.toLocaleDateString('ru-RU', { year: 'numeric', month: 'short', day: 'numeric' });
}

function escapeHtml(s) {
  return String(s ?? '').replace(/[&<>"']/g, (c) => ({
    '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;',
  }[c]));
}

function sanitizeSnippet(html) {
  return escapeHtml(html)
    .replace(/&lt;mark&gt;/g, '<mark>')
    .replace(/&lt;\/mark&gt;/g, '</mark>');
}

function switchMode(mode) {
  if (embedded && mode === 'fpv') mode = 'thicket';
  state.mode = mode;
  els.modeBtns.forEach((b) => b.classList.toggle('active', b.dataset.mode === mode));
  Object.entries(els.views).forEach(([k, el]) => el.classList.toggle('active', k === mode));

  if (mode === 'thicket') {
    requestAnimationFrame(() => thicket.resize());
  }
  fpv.setActive(mode === 'fpv');
}

function switchLayout(layout) {
  state.layoutMode = layout;
  els.layoutBtns.forEach((b) => b.classList.toggle('active', b.dataset.layout === layout));
  thicket.setLayoutMode(layout);
  fpv.setLayoutMode(layout);
}

let searchTimer;
let searchGeneration = 0;
let lexicalRequest;
let backgroundSearch;
const indexedResults = document.getElementById('indexed-results');
const folderResultsHeading = document.getElementById('folder-results-heading');

function invalidateSearch() {
  clearTimeout(searchTimer);
  lexicalRequest?.abort();
  backgroundSearch?.abort();
  indexedResults.hidden = true;
  folderResultsHeading.hidden = true;
  return ++searchGeneration;
}

function scheduleSearch() {
  invalidateSearch();
  searchTimer = setTimeout(runSearch, 85);
}

function renderSearchHits(hits) {
  state.hits = hits;
  const isFiltered = Boolean(state.query.trim() || state.species || state.grove || state.onlyDups);
  renderTable(hits);
  thicket.setSearchHits(hits, isFiltered);
  fpv.setSearchHits(hits, isFiltered);
}

function updateSearchView() {
  if (!embedded) return;
  const searching = Boolean(state.query.trim());
  document.body.classList.toggle('has-query', searching);
  if (searching && state.mode !== 'table') switchMode('table');
}

async function refineFolderResults(params, baseline, signal) {
  const hasExactMatch = baseline.slice(0, 3).some(hit => ['exact', 'hybrid'].includes(hit.match_kind));
  const canRefine = !baseline.length || baseline.some(hit => hit.match_kind === 'partial');
  if (hasExactMatch || !canRefine || params.get('q')?.trim().split(/\s+/).length < 2) return;
  const indexed = new Map(baseline.map(hit => [hit.id, hit.rel_path]));
  for (const delay of [0, 4000, 8000, 15000, 30000, 60000]) {
    if (delay) await new Promise(resolve => {
      const timer = setTimeout(resolve, delay);
      signal.addEventListener('abort', () => { clearTimeout(timer); resolve(); }, { once: true });
    });
    if (signal.aborted) return;
    const response = await fetch('api/search/semantic?' + params, { method: 'POST', signal });
    if (response.status === 429) continue;
    if (!response.ok) return;
    const { hits = [], semantic } = await response.json();
    if (signal.aborted) return;
    const ranked = hits.filter(hit => indexed.get(hit.id) === hit.rel_path || hit.match_kind === 'semantic');
    if (ranked.length) {
      const promotedIds = new Set(ranked.map(hit => hit.id));
      renderSearchHits([...ranked, ...baseline.filter(hit => !promotedIds.has(hit.id))]);
    }
    if (!semantic?.preparing) return;
  }
}

async function searchOtherSources(query, params, baseline, signal) {
  const searchLibrary = import('/qdrant-visualizer/search.js').then(module => {
    if (!signal.aborted) return module.searchLibrary(query, signal, searchLink.get('dataset'));
  });
  const refineFolder = baseline.then(hits => {
    if (!signal.aborted && hits) return refineFolderResults(params, hits, signal);
  });
  await Promise.allSettled([searchLibrary, refineFolder]);
}

async function runSearch(showAll = false) {
  const generation = invalidateSearch();
  lexicalRequest = new AbortController();
  const question = state.query.trim();
  updateSearchView();
  const params = new URLSearchParams();
  if (question) params.set('q', question);
  if (state.species) params.set('species', state.species);
  if (state.grove) params.set('grove', state.grove);
  if (state.onlyDups) params.set('dups', '1');
  else if (document.getElementById('collapse-copies').checked) params.set('dups', 'collapse');
  if (state.subfolder) params.set('folder', state.subfolder);
  if (state.topic) params.set('topic', state.topic);
  if (state.manualTopic) params.set('manual_topic', state.manualTopic);
  if (state.minSize) params.set('min_size', state.minSize);
  if (state.onlyVersions) params.set('versions', 'true');
  if (state.dateFilter !== 'all') {
    const days = state.dateFilter === 'old' ? 365 : parseInt(state.dateFilter, 10);
    params.set(state.dateFilter === 'old' ? 'before' : 'after', Math.floor(Date.now()/1000) - days*86400);
  }
  if (showAll === true) params.set('all', 'true');
  params.set('limit', '250');

  const baseline = fetch('api/search?' + params, { signal: lexicalRequest.signal }).then(async response => {
    if (!response.ok) return;
    const data = await response.json();
    if (generation !== searchGeneration) return;
    const hits = data.hits || [];
    document.getElementById('show-all-results').hidden = showAll === true || hits.length < 250;
    const total = data.total.toLocaleString('ru-RU');
    els.searchMeta.textContent = question && embedded ? `${total} в папке` : `${total} · ${data.elapsed_ms} мс`;
    renderSearchHits(hits);
    return hits;
  }).catch(() => undefined);

  if (embedded && question && question.length <= 500) {
    backgroundSearch = new AbortController();
    const { signal } = backgroundSearch;
    searchTimer = setTimeout(() => void searchOtherSources(question, params, baseline, signal), 650);
  }
  await baseline;
}

function semanticTopicForHit(h) {
  const sgroves = state.forest?.semantic_groves || [];
  if (!sgroves.length) return h.grove || 'Общая поляна';
  let best = sgroves[0].label;
  let bestD = Infinity;
  for (const g of sgroves) {
    const d = (h.sx - g.x) ** 2 + (h.scz - g.z) ** 2;
    if (d < bestD) {
      bestD = d;
      best = g.label;
    }
  }
  return best;
}

function highlightQueryTerms(escapedHtml, query) {
  const q = (query || '').trim();
  if (!q || escapedHtml.includes('<mark>')) return escapedHtml;
  const terms = q
    .split(/[\s,.;:!?()\[\]«»"]+/)
    .map((t) => t.trim())
    .filter((t) => t.length >= 2)
    .slice(0, 6);
  if (!terms.length) return escapedHtml;
  const pattern = terms.map((t) => t.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('|');
  try {
    return escapedHtml.replace(new RegExp(`(${pattern})`, 'gi'), '<mark>$1</mark>');
  } catch {
    return escapedHtml;
  }
}

function formatSummary(h) {
  if (!h.snippet || !h.snippet.trim()) return '';
  const query = state.query.trim();
  if (!query) return sanitizeSnippet(h.snippet);
  const plain = h.snippet.replace(/<\/?mark>/g, '');
  const escaped = query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const exact = new RegExp(escaped, 'i').exec(plain);
  if (exact && exact.index > 0) {
    return `…${highlightQueryTerms(sanitizeSnippet(plain.slice(exact.index)), query)}`;
  }
  return highlightQueryTerms(sanitizeSnippet(h.snippet), query);
}

function dirFromRelPath(relPath, fallbackGrove) {
  if (!relPath) return fallbackGrove || '';
  const idx = relPath.lastIndexOf('/');
  return idx > 0 ? relPath.slice(0, idx) : (fallbackGrove || 'Корень папки');
}

function renderHitRow(h) {
  const st = SPECIES_STYLE[h.species] || SPECIES_STYLE.other;
  const dup = h.dup_count > 1 ? `<span class="dup-chip">×${h.dup_count}</span>` : '';
  const ver = h.version_count > 1
    ? `<span class="ver-chip ${h.is_latest_version ? '' : 'old'}">v${h.version_count}${h.is_latest_version ? ' · свежая' : ''}</span>`
    : '';
  const mchip = state.query.trim() && h.match_kind === 'semantic'
    ? `<span class="match-chip semantic">Смысл</span>`
    : state.query.trim() && h.match_kind === 'partial'
    ? `<span class="match-chip">По части запроса</span>`
    : '';
  const sel = h.id === state.selectedId ? ' selected' : '';
  const folderPath = dirFromRelPath(h.rel_path, h.grove);
  const showFolder = folderPath && folderPath !== 'Корень папки';
  const summaryHtml = formatSummary(h);
  const nameHtml = state.query.trim()
    ? highlightQueryTerms(escapeHtml(h.name), state.query)
    : escapeHtml(h.name);
  return `<tr data-id="${h.id}" class="${sel}">
    <td class="doc-cell">
      <div class="doc-title-row">
        <span class="swatch" style="width:8px;height:8px;border-radius:50%;background:${st.color};flex-shrink:0;margin-top:6px"></span>
        <div class="doc-body">
          <div class="doc-name-line">
            <button type="button" class="fname doc-open" title="${escapeHtml(h.rel_path)}" aria-controls="inspector">${nameHtml}</button>
            ${mchip}${ver}${dup}
          </div>
          ${summaryHtml ? `<div class="doc-excerpt">${summaryHtml}</div>` : ''}
          ${showFolder ? `<div class="doc-path">${escapeHtml(folderPath)}</div>` : ''}
        </div>
      </div>
    </td>
    <td class="num-cell">${fmtBytes(h.size)}</td>
    <td class="num-cell">${fmtDate(h.mtime)}</td>
  </tr>`;
}

function applyTableFiltersAndSort(hits) {
  let visible = hits;
  if (state.query.trim() && !state.userSort) return visible;
  // Sort (when user clicked a column header or browsing without query)
  const dir = state.sortDir === 'asc' ? 1 : -1;
  visible = visible.slice().sort((a, b) => {
    if (state.sortBy === 'name') return a.name.localeCompare(b.name, 'ru') * dir;
    if (state.sortBy === 'grove') return a.grove.localeCompare(b.grove, 'ru') * dir;
    if (state.sortBy === 'size') return ((a.size || 0) - (b.size || 0)) * dir;
    return ((a.mtime || 0) - (b.mtime || 0)) * dir;
  });
  return visible;
}

function renderTable(hits) {
  const visible = applyTableFiltersAndSort(hits);
  if (!visible.length) {
    els.tableBody.innerHTML = '';
    els.tableEmpty.classList.remove('hidden');
    return;
  }
  els.tableEmpty.classList.add('hidden');

  if (state.groupBy === 'none' || state.query.trim()) {
    els.tableBody.innerHTML = visible.map(renderHitRow).join('');
    return;
  }

  const groups = new Map();
  for (const h of visible) {
    let key = '';
    if (state.groupBy === 'semantic') {
      key = `Смысловая поляна: ${semanticTopicForHit(h)}`;
    } else if (state.groupBy === 'grove') {
      key = `Роща: ${h.grove}`;
    } else if (state.groupBy === 'versions') {
      key = h.version_count > 1 ? `Файлы с версиями (v2+)` : `Одиночные файлы (без версий)`;
    } else if (state.groupBy === 'species') {
      key = (SPECIES_STYLE[h.species] || SPECIES_STYLE.other).label;
    }
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(h);
  }

  const html = [];
  for (const [gLabel, items] of groups.entries()) {
    const totalSz = items.reduce((acc, x) => acc + (x.size || 0), 0);
    html.push(`<tr class="group-row"><td colspan="3">${escapeHtml(gLabel)}<span class="group-row-meta">${items.length} файлов · ${fmtBytes(totalSz)}</span></td></tr>`);
    for (const h of items) {
      html.push(renderHitRow(h));
    }
  }
  els.tableBody.innerHTML = html.join('');
}

async function selectFile(id) {
  state.selectedId = id;
  state.selectedFile = null;
  document.getElementById('insp-action-status').hidden = true;
  document.getElementById('insp-ask-result').replaceChildren();
  thicket.setSelected(id);
  fpv.setSelected(id);

  document.querySelectorAll('#table-body tr.selected').forEach((tr) => tr.classList.remove('selected'));
  const activeRow = document.querySelector(`#table-body tr[data-id="${id}"]`);
  if (activeRow) activeRow.classList.add('selected');

  await loadInspector(id);
}

async function loadInspector(id, pendingFile = null) {
  const res = await fetch(`api/file/${id}`);
  if (!res.ok) return;
  const detail = await res.json();
  if (state.selectedId !== id) return;
  if (pendingFile && (state.selectedFile !== pendingFile || els.inspector.classList.contains('hidden'))) return;
  state.selectedFile = detail.file;
  renderInspector(detail);
}

function renderInspector(detail) {
  const f = detail.file;
  const st = SPECIES_STYLE[f.species] || SPECIES_STYLE.other;
  const engineering = ['dwg', 'rvt'].includes(f.ext);

  els.inspSpecies.innerHTML = `<span style="width:8px;height:8px;border-radius:50%;background:${st.color}"></span> ${escapeHtml(embedded ? (f.ext || st.label).toUpperCase() : st.label)}`;
  els.inspName.textContent = f.name;
  els.inspPath.textContent = f.rel_path === f.name ? '' : f.rel_path;
  els.inspOpen.textContent = engineering ? 'Открыть оригинал' : 'Открыть';
  const project = detail.project_data;
  document.getElementById('insp-project').classList.toggle('hidden', !project);
  document.getElementById('insp-project-status').hidden = !project?.projection_truncated;
  document.getElementById('insp-project-result').innerHTML = project ? renderProjectData(project) : '';
  document.getElementById('insp-topics-input').value = (detail.annotations?.topics || []).join(', ');
  const suggested = document.getElementById('insp-suggested-topic');
  suggested.hidden = !detail.annotations?.suggested_topic;
  suggested.textContent = detail.annotations?.suggested_topic ? `Предложенная тема · ${detail.annotations.suggested_topic}` : '';
  document.getElementById('insp-topics-status').hidden = true;

  const statusLabels = {
    indexed: 'Текст в индексе',
    ocr: 'Есть распознанный текст',
    pending: 'Ожидает разбора',
    ocr_pending: 'Ожидает OCR',
    archive_names: 'Имена файлов в архиве',
    empty: 'Нет текста',
    skipped: 'Только метаданные',
    error: 'Не удалось разобрать',
  };
  els.inspMeta.innerHTML = `
    <div><span>Роща</span><strong>${escapeHtml(f.grove)}</strong></div>
    <div><span>Размер</span><strong>${fmtBytes(f.size)}</strong></div>
    <div><span>Изменён</span><strong>${fmtDate(f.mtime)}</strong></div>
    <div><span>Индекс</span><strong>${statusLabels[f.text_status] || f.text_status}</strong></div>
  `;

  const coverage = detail.engineering_coverage;
  const pdf = detail.pdf_read;
  const zip = detail.archive_read;
  const pdfCoverage = pdf ? [
    pdf.recognized_pages > 0 && `Распознано страниц: ${pdf.recognized_pages}.`,
    pdf.deferred_pages > 0 && `Без распознавания осталось страниц: ${pdf.deferred_pages}.`,
    pdf.failed_pages > 0 && `Не удалось извлечь текст со страниц: ${pdf.failed_pages}.`,
    pdf.text_truncated && 'Достигнут предел текста для поиска.',
  ].filter(Boolean).join(' ') : '';
  const archiveCoverage = zip ? [
    `Имена в индексе: ${zip.indexed_names}.`,
    `Файлы с текстом: ${zip.indexed_texts}.`,
    zip.skipped > 0 && `Без текста или пропущено: ${zip.skipped}.`,
    zip.text_truncated && 'Обход архива остановился по лимиту.',
  ].filter(Boolean).join(' ') : '';
  if (coverage) {
    const format = new Intl.NumberFormat('ru-RU');
    const plural = new Intl.PluralRules('ru-RU');
    const count = (n) => `${format.format(n)} ${{one: 'запись', few: 'записи'}[plural.select(n)] || 'записей'}`;
    const lines = [`В индексе ${count(coverage.records_indexed)}.`];
    if (coverage.records_indexed < coverage.records_read) lines.push(`Прочитано: ${count(coverage.records_read)}.`);
    if (coverage.records_omitted > 0) lines.push(`Пропущено при чтении: ${count(coverage.records_omitted)}.`);
    const stopReasons = {
      time_limit: 'Чтение остановлено по времени. Сохранены обработанные записи.',
      record_limit: 'Достигнут предел числа записей.',
      reader_limit: 'Достигнут предел данных читалки.',
      reader_error: 'Чтение прервалось. Сохранены проверенные записи.',
    };
    const stopReason = stopReasons[coverage.reader_stop];
    if (stopReason) lines.push(stopReason);
    else if (coverage.reader_reported_gaps) lines.push('Читалка сообщила о неполных данных модели.');
    if (coverage.text_truncated) lines.push('Достигнут предел текста для поиска.');
    els.inspCoverage.textContent = lines.join(' ');
  } else {
    els.inspCoverage.textContent = pdfCoverage || archiveCoverage;
  }
  els.inspCoverageBox.classList.toggle('hidden', !coverage && !pdfCoverage && !archiveCoverage);

  const hit = engineering && state.query.trim() && state.hits.find((item) => item.id === f.id);
  const match = hit && formatSummary(hit)
    .split(/\s+(?:(?:properties|identifiers)\s*\/|ID:|Сохранённые свойства объекта)/u)
    .find((part) => part.includes('<mark>'));
  els.inspSummaryBox.querySelector('h3').textContent = match ? 'Найдено в индексе' : 'Краткое содержание';
  if (match) {
    els.inspSummary.innerHTML = match;
    els.inspSummaryBox.classList.remove('hidden');
  } else if (!embedded && !engineering && f.snippet_preview && f.snippet_preview.trim()) {
    els.inspSummary.textContent = f.snippet_preview;
    els.inspSummaryBox.classList.remove('hidden');
  } else {
    els.inspSummary.textContent = '';
    els.inspSummaryBox.classList.add('hidden');
  }
  if (engineering && hit && !inspAskInput.value.trim()) inspAskInput.value = state.query.trim();
  if (els.inspAiSummary) {
    els.inspAiSummary.disabled = false;
    els.inspAiSummary.textContent = '✦ AI-саммари';
  }

  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'svg'].includes(f.ext)) {
    els.inspMedia.innerHTML = `<img src="api/file/${f.id}/raw" alt="${escapeHtml(f.name)}" loading="lazy" />`;
    els.inspMedia.classList.remove('hidden');
  } else {
    els.inspMedia.innerHTML = '';
    els.inspMedia.classList.add('hidden');
  }

  if (detail.text_preview && detail.text_preview.trim()) {
    els.inspTextTitle.textContent = f.text_status === 'ocr'
      ? 'Извлечённый и распознанный текст'
      : engineering ? 'Извлечённый текст индекса' : 'Содержимое из индекса';
    els.inspTextSec.open = false;
    els.inspText.textContent = detail.text_preview;
    els.inspTextSec.classList.remove('hidden');
  } else {
    els.inspTextSec.classList.add('hidden');
  }

  if (detail.versions && detail.versions.length > 1) {
    els.inspVersionsCount.textContent = detail.versions.length;
    els.inspVersions.innerHTML = detail.versions.map((v, idx) => {
      const badge = idx === 0 ? ' · свежая' : '';
      const cur = v.id === f.id ? ' (текущий)' : '';
      return `<li><button data-jump="${v.id}"><strong>${escapeHtml(v.name)}${cur}</strong><span>${fmtDate(v.mtime)} · ${fmtBytes(v.size)}${badge} · ${escapeHtml(v.grove)}</span></button></li>`;
    }).join('');
    els.inspVersionsSec.classList.remove('hidden');
  } else {
    els.inspVersionsSec.classList.add('hidden');
  }

  if (detail.duplicates && detail.duplicates.length) {
    els.inspDupsCount.textContent = detail.duplicates.length;
    els.inspDups.innerHTML = detail.duplicates.map((d) =>
      `<li><button data-jump="${d.id}"><strong>${escapeHtml(d.name)}</strong><span>${escapeHtml(d.rel_path)}</span></button></li>`
    ).join('');
    els.inspDupsSec.classList.remove('hidden');
  } else {
    els.inspDupsSec.classList.add('hidden');
  }

  if (detail.neighbors && detail.neighbors.length) {
    els.inspNeighbors.innerHTML = detail.neighbors.map((n) =>
      `<li><button data-jump="${n.id}"><strong>${escapeHtml(n.name)}</strong><span>${escapeHtml(n.rel_path)} · ${fmtBytes(n.size)}</span></button></li>`
    ).join('');
    els.inspNeighborsSec.classList.remove('hidden');
  } else {
    els.inspNeighborsSec.classList.add('hidden');
  }

  els.inspector.classList.remove('hidden');
  updateChatBridgeLink();
  if (state.mode === 'thicket') requestAnimationFrame(() => thicket.resize());
  if (state.mode === 'fpv') requestAnimationFrame(() => fpv.resize());
}

function renderFilters(status) {
  const pills = [
    `<button class="pill ${state.species === '' ? 'active' : ''}" data-species="">Все <span class="cnt">${status.total_files.toLocaleString('ru-RU')}</span></button>`,
  ];
  for (const sp of status.species || []) {
    const st = SPECIES_STYLE[sp.species] || SPECIES_STYLE.other;
    const act = state.species === sp.species ? 'active' : '';
    const humanLabel = sp.label.includes(' · ') ? sp.label.split(' · ')[1] : sp.label;
    pills.push(`<button class="pill ${act}" data-species="${sp.species}">
      <span class="swatch" style="background:${st.color}"></span>
      ${escapeHtml(humanLabel)}
      <span class="cnt">${sp.count.toLocaleString('ru-RU')}</span>
    </button>`);
  }
  els.speciesPills.innerHTML = pills.join('');

  const curGrove = els.groveSelect.value;
  const opts = ['<option value="">Все рощи</option>'];
  for (const g of status.groves || []) {
    opts.push(`<option value="${escapeHtml(g.label)}">${escapeHtml(g.label)} (${g.count})</option>`);
  }
  els.groveSelect.innerHTML = opts.join('');
  els.groveSelect.value = curGrove;

  els.dupBadge.textContent = status.dup_files
    ? `${status.dup_files} · ${fmtBytes(status.dup_wasted_bytes)}`
    : '0';
}

async function loadForest() {
  const res = await fetch('api/forest');
  if (!res.ok) return;
  const data = await res.json();
  state.forest = data;
  state.forestLoaded = true;
  thicket.setForest(data);
  fpv.setForest(data);
}

let lastPhase = '';
let lastRevision = '';
let pollTimer = null;
let statusRequest = 0;
const folderRegistry = document.getElementById('folder-registry');
let registryLoad;
let registryRevision = '';

function resetRegistry() {
  registryLoad?.abort();
  registryLoad = undefined;
  registryRevision = '';
  folderRegistry.hidden = true;
}

function renderRegistry(value) {
  const files = value.files || [];
  folderRegistry.hidden = !value.row_count && !files.length;
  if (folderRegistry.hidden) return;
  const number = (count) => count.toLocaleString('ru-RU');
  const rowsLabel = {one:'строка', few:'строки', many:'строк', other:'строки'}[new Intl.PluralRules('ru').select(value.row_count)];
  document.getElementById('folder-registry-title').textContent = value.row_count
    ? `Сводный реестр · ${number(value.row_count)} ${rowsLabel}`
    : `Реестр файлов · ${number(value.total_files)}`;
  const notes = [value.row_count
    ? `Подключённые папки · строками представлены ${number(value.contributing_files)} из ${number(value.total_files)} файлов.`
    : `Подключённые папки · ${number(value.total_files)} файлов.`];
  if (value.invalid_files) notes.push(`Файлов с недоступными данными — ${number(value.invalid_files)}.`);
  if (value.invalid_examples.length) notes.push(`Среди них — ${value.invalid_examples.join(', ')}.`);
  if (value.partial_files) notes.push(`Частично прочитанных источников — ${number(value.partial_files)}.`);
  if (value.limited) notes.push('Достигнут предел одной сборки, реестр частичный.');
  document.getElementById('folder-registry-coverage').textContent = notes.join(' ');
  const download = document.getElementById('folder-registry-download');
  download.hidden = !value.download;
  if (value.download) download.href = value.download;
  const tables = value.groups.map((group) => {
    const list = group.preview.map((row) => {
      const cells = row.values.filter(([, cell]) => cell)
        .map(([label, cell]) => `<strong>${escapeHtml(label)}</strong> · ${escapeHtml(cell)}`).join(' · ');
      const sources = row.sources.map((source) => {
        const label = [source.name, source.label].filter(Boolean).join(' · ');
        return `<a href="${escapeHtml(source.href)}" target="_blank" rel="noopener">${escapeHtml(label)}</a>`;
      }).join(' · ');
      return `<li>${cells}<br><small>${sources}</small></li>`;
    }).join('');
    return `<section><h3>${escapeHtml(group.title)} · ${number(group.count)}</h3><ul>${list}</ul></section>`;
  }).join('');
  const filePreview = files.map(({id, name, annotations}) => {
    const topics = annotations.topics.length ? annotations.topics.join(', ') : annotations.suggested_topic || '';
    return `<li><div class="doc-name-line"><button class="fname doc-open" type="button" data-registry-file="${id}">${escapeHtml(name)}</button></div>`
      + (topics ? `<br><small>${escapeHtml(topics)}</small>` : '')
      + (annotations.summary ? `<p>${escapeHtml(annotations.summary)}</p>` : '') + '</li>';
  }).join('');
  document.getElementById('folder-registry-preview').innerHTML = tables
    + (filePreview ? `<section><h3>Краткое содержание файлов</h3><ul>${filePreview}</ul></section>` : '');
}

folderRegistry.addEventListener('click', (event) => {
  const target = event.target.closest('[data-registry-file]');
  if (target) void selectFile(Number(target.dataset.registryFile));
});

async function syncRegistry(status) {
  if (!embedded || !status.root || status.phase !== 'ready') {
    resetRegistry();
    return;
  }
  if (!status.index_revision || registryRevision === status.index_revision) return;
  resetRegistry();
  const reader = new AbortController();
  registryLoad = reader;
  registryRevision = status.index_revision;
  try {
    const response = await fetch('api/project-registry', { signal: reader.signal });
    if (!response.ok) throw new Error('registry unavailable');
    const value = await response.json();
    if (reader.signal.aborted) return;
    if (value.index_revision === registryRevision) renderRegistry(value);
    else registryRevision = '';
  } catch {
    if (!reader.signal.aborted) registryRevision = '';
  }
}

async function pollStatus() {
  clearTimeout(pollTimer);
  const request = ++statusRequest;
  try {
    const res = await fetch('api/status');
    if (!res.ok) throw new Error('status unavailable');
    const st = await res.json();
    if (request !== statusRequest) return;
    void syncRegistry(st);

    // Sync root selector
    const needsFolder = embedded && !st.root;
    document.getElementById('empty-folder-btn').hidden = !needsFolder;
    els.tableEmpty.querySelector('h3').textContent = needsFolder ? 'Откройте папку с документами' : 'Совпадений нет';
    els.tableEmpty.querySelector('p').textContent = needsFolder ? 'Для поиска по файлам достаточно выбрать папку на диске.' : 'Измените запрос или снимите фильтры.';
    if (st.root) {
      let exists = Array.from(els.rootSelect.options).some((o) => o.value === st.root);
      if (!exists) {
        const opt = document.createElement('option');
        opt.value = st.root;
        opt.textContent = st.root.split(/[/\\]/).pop() || st.root;
        els.rootSelect.appendChild(opt);
      }
      els.rootSelect.value = st.root;
    }

    els.statusPill.className = `status-pill ${st.phase}`;
    if (st.phase === 'scanning') {
      els.statusText.textContent = 'Сканирование леса…';
    } else if (st.phase === 'extracting') {
      els.statusText.textContent = `Текст: ${st.text_extracted} / ${st.text_total}`;
    } else if (st.phase === 'ocr') {
      els.statusText.textContent = `OCR: ${st.ocr_done} / ${st.ocr_total}`;
    } else if (st.phase === 'embedding') {
      els.statusText.textContent = `Нейро-индекс: ${st.neural_done} / ${st.neural_total}`;
    } else if (st.phase === 'error') {
      els.statusText.textContent = 'Ошибка записи индекса';
    } else if (st.neural_done < st.neural_total) {
      els.statusText.textContent = `Поиск доступен · нейроиндекс ${st.neural_done} из ${st.neural_total}`;
    } else {
      const vecPart = st.vec_bytes ? ` · int8 ${fmtBytes(st.vec_bytes)}` : '';
      els.statusText.textContent = `Готов · ${st.total_files.toLocaleString('ru-RU')}${vecPart}`;
    }
    const navHint = document.getElementById('nav-status-hint');
    if (navHint) {
      const dbPart = st.db_bytes ? ` · база ${fmtBytes(st.db_bytes)}` : '';
      const covPart = st.text_total > 0 && st.text_extracted < st.text_total
        ? `текст ${st.text_extracted}/${st.text_total}`
        : `${st.total_files.toLocaleString('ru-RU')} файлов`;
      navHint.textContent = `${covPart}${dbPart}`;
    }
    const semBtn = document.getElementById('semantic-enable-btn');
    const semLbl = document.getElementById('semantic-state-label');
    const semSz = document.getElementById('semantic-size-label');
    if (semBtn && semLbl) {
      if (st.semantic_enabled) {
        semLbl.textContent = st.phase === 'embedding'
          ? `Смысловой индекс: ${st.neural_done}/${st.neural_total}`
          : 'Смысловой индекс: включён';
        semBtn.classList.add('enabled');
        semBtn.disabled = true;
      } else {
        semLbl.textContent = 'Смысловой индекс: выкл · Включить';
        semBtn.classList.remove('enabled');
        semBtn.disabled = false;
      }
      if (semSz) {
        semSz.textContent = st.db_bytes ? `Индекс на диске: ${fmtBytes(st.db_bytes)}` : '';
      }
    }

    renderIndexPanel(st);

    if (st.total_files > 0 && (!state.forestLoaded || lastPhase === 'scanning')) {
      renderFilters(st);
      await loadForest();
      await runSearch();
    } else if (st.phase === 'ready' && (lastPhase !== 'ready' || lastRevision !== st.index_revision)) {
      renderFilters(st);
      await loadForest();
      await runSearch();
    } else if ((st.phase === 'ocr' && lastPhase === 'extracting') || (st.phase === 'embedding' && lastPhase === 'ocr')) {
      await loadForest();
    }
    if (st.phase !== lastPhase && ['ocr', 'embedding', 'ready'].includes(st.phase)
        && state.selectedFile?.text_status === 'pending' && !els.inspector.classList.contains('hidden')) {
      await loadInspector(state.selectedFile.id, state.selectedFile);
    }
    if (request !== statusRequest) return;
    lastPhase = st.phase;
    lastRevision = st.index_revision;

    if (st.phase !== 'ready' && st.phase !== 'error') {
      pollTimer = setTimeout(pollStatus, 900);
    } else if (embedded && !document.hidden) {
      pollTimer = setTimeout(pollStatus, 6000);
    }
  } catch {
    if (request === statusRequest) pollTimer = setTimeout(pollStatus, 1500);
  }
}

if (embedded) document.addEventListener('visibilitychange', () => {
  if (!document.hidden) void pollStatus();
});

document.getElementById('show-all-results').onclick = () => runSearch(true);

// Event wiring
els.modeBtns.forEach((btn) => {
  btn.addEventListener('click', () => switchMode(btn.dataset.mode));
});
els.layoutBtns.forEach((btn) => {
  btn.addEventListener('click', () => switchLayout(btn.dataset.layout));
});

fetch('api/roots').then(async (res) => {
  if (!res.ok) return;
  for (const path of await res.json()) {
    if (!Array.from(els.rootSelect.options).some((o) => o.value === path)) {
      els.rootSelect.add(new Option(path.split(/[/\\]/).pop(), path));
    }
  }
}).catch(() => { /* The active folder also arrives in /api/status. */ });

els.rootSelect.addEventListener('change', () => {
  if (els.rootSelect.value) openFolder(els.rootSelect.value).catch(showFolderError);
});

els.searchInput.addEventListener('input', (e) => {
  state.query = e.target.value;
  scheduleSearch();
});

els.speciesPills.addEventListener('click', (e) => {
  const btn = e.target.closest('button[data-species]');
  if (!btn) return;
  state.species = btn.dataset.species;
  els.speciesPills.querySelectorAll('.pill').forEach((p) => p.classList.toggle('active', p === btn));
  runSearch();
});

els.groveSelect.addEventListener('change', (e) => {
  state.grove = e.target.value;
  runSearch();
});

document.getElementById('collapse-copies').addEventListener('change', () => {
  state.onlyDups = false;
  els.dupToggle.classList.remove('active');
  runSearch();
});

els.dupToggle.addEventListener('click', () => {
  document.getElementById('collapse-copies').checked = false;
  state.onlyDups = !state.onlyDups;
  els.dupToggle.classList.toggle('active', state.onlyDups);
  runSearch();
});

els.tableBody.addEventListener('click', async (e) => {
  const tr = e.target.closest('tr[data-id]');
  if (!tr) return;
  const id = Number(tr.dataset.id);
  const fromKeyboard = e.detail === 0 && e.target.closest('.doc-open');
  await selectFile(id);
  if (fromKeyboard && state.selectedId === id && state.selectedFile) els.inspName.focus();
});

els.inspClose.addEventListener('click', () => {
  const returnFocus = els.inspector.contains(document.activeElement);
  els.inspector.classList.add('hidden');
  if (returnFocus && state.selectedId !== null) {
    els.tableBody.querySelector(`tr[data-id="${state.selectedId}"] .doc-open`)?.focus();
  }
  if (state.mode === 'thicket') requestAnimationFrame(() => thicket.resize());
  if (state.mode === 'fpv') requestAnimationFrame(() => fpv.resize());
});

async function openSelected(action) {
  const file = state.selectedFile;
  if (!file) return;
  const status = document.getElementById('insp-action-status');
  try {
    const response = await fetch(`api/file/${file.id}/${action}`, { method: 'POST' });
    if (state.selectedFile !== file) return;
    status.textContent = response.status === 409
      ? 'Папка или оригинал изменились. Обновите каталог и выберите файл снова.'
      : response.ok
        ? 'Команда передана приложению на компьютере, где запущен Лес.'
        : 'Оригинал недоступен. Обновите поиск и проверьте файл.';
    status.hidden = false;
  } catch (_) {
    if (state.selectedFile !== file) return;
    status.textContent = 'Не удалось связаться с Лесом.';
    status.hidden = false;
  }
}
els.inspReveal.addEventListener('click', () => openSelected('reveal'));
els.inspOpen.addEventListener('click', () => openSelected('open'));

function projectLocation(source = {}) {
  const place = [
    source.page && `стр. ${source.page}`,
    source.sheet && `лист «${source.sheet}»`,
    source.row && `строка ${source.row}`,
    source.handle && (source.method === 'table_definition' ? `Блок DWG ${source.handle}` : `DWG ${source.handle}`),
    source.element_id && `ElementId ${source.element_id}`,
    !source.row && source.line && `строка текста ${source.line}`,
  ].filter(Boolean).join(' · ');
  return place ? ` <small class="muted">${escapeHtml(place)}</small>` : '';
}

function renderProjectData(data) {
  const titles = {
    project_contents: 'Состав проекта',
    sheet_register: 'Ведомость листов',
    room_schedule: 'Экспликация помещений',
    specification: 'Спецификация',
    calculation_table: 'Расчётная таблица',
    cad_table: 'Таблица DWG',
  };
  const fields = data.fields.map((field) =>
    `<li><strong>${escapeHtml(field.label)}</strong> · ${escapeHtml(String(field.value))}${projectLocation(field.source)}</li>`);
  const tables = data.tables.map((table) => {
    const rows = table.rows.map((row) => {
      const cells = row.cells.flatMap((cell, index) => {
        if (cell === null) return [];
        const value = cell?.formula_cache === 'missing' ? 'Формула без сохранённого значения' : String(cell);
        const column = table.columns[index] || `Колонка ${index + 1}`;
        return `<strong>${escapeHtml(column)}</strong> · ${escapeHtml(value)}`;
      });
      return `<li>${cells.join(' · ') || 'Пустая строка'}${projectLocation(row.source)}</li>`;
    });
    const title = table.title || titles[table.kind] || 'Таблица';
    return `<details class="ask-details"><summary>${escapeHtml(title)}${projectLocation(table.source)} (${rows.length})</summary><ul>${rows.join('')}</ul></details>`;
  });
  return (fields.length ? `<ul>${fields.join('')}</ul>` : '') + tables.join('');
}

if (els.inspAiSummary) {
  els.inspAiSummary.addEventListener('click', async () => {
    const id = state.selectedId;
    if (!id) return;
    els.inspAiSummary.disabled = true;
    els.inspAiSummary.textContent = '✦ Генерация…';
    try {
      const res = await fetch(`api/file/${id}/summarize`, { method: 'POST' });
      if (!res.ok) {
        const msg = await res.text();
        els.inspSummary.textContent = msg || 'Локальная LLM недоступна';
        els.inspSummaryBox.classList.remove('hidden');
        return;
      }
      const data = await res.json();
      if (data.summary) {
        els.inspSummary.textContent = data.summary;
        els.inspSummaryBox.classList.remove('hidden');
        if (state.selectedFile && state.selectedFile.id === id) {
          state.selectedFile.snippet_preview = data.summary;
        }
        resetRegistry();
        void pollStatus();
        const hit = state.hits.find((h) => h.id === id);
        if (hit) {
          hit.snippet = data.summary;
          renderTable(state.hits);
        }
      }
    } finally {
      els.inspAiSummary.disabled = false;
      els.inspAiSummary.textContent = '✦ AI-саммари';
    }
  });
}
els.inspGotoThicket.addEventListener('click', () => {
  if (!state.selectedFile) return;
  switchMode('thicket');
  const fx = state.layoutMode === 'semantic' ? state.selectedFile.sx : state.selectedFile.x;
  const fz = state.layoutMode === 'semantic' ? state.selectedFile.sz : state.selectedFile.z;
  setTimeout(() => thicket.focusPoint(fx, fz, 10), 60);
});
els.inspGoto3d.addEventListener('click', () => {
  if (!state.selectedFile) return;
  switchMode('fpv');
  const tree = state.forest?.trees?.find((t) => t.id === state.selectedFile.id);
  setTimeout(() => fpv.flyToTree(tree || state.selectedFile), 160);
});

els.inspector.addEventListener('click', (e) => {
  const btn = e.target.closest('button[data-jump]');
  if (!btn) return;
  selectFile(Number(btn.dataset.jump));
});

// Thicket controls
document.getElementById('thicket-zoom-in').addEventListener('click', () => thicket.zoomBy(1.35));
document.getElementById('thicket-zoom-out').addEventListener('click', () => thicket.zoomBy(1 / 1.35));
document.getElementById('thicket-reset').addEventListener('click', () => thicket.resetView());
document.getElementById('thicket-focus-hits').addEventListener('click', () => thicket.focusHits());

// 3D HUD controls
document.getElementById('fpv-prev-hit').addEventListener('click', () => fpv.stepHit(-1));
document.getElementById('fpv-next-hit').addEventListener('click', () => fpv.stepHit(1));
document.getElementById('fpv-tour').addEventListener('click', (e) => {
  const on = fpv.toggleTour();
  e.target.textContent = on ? 'Пауза тропы' : 'Тропа поиска';
});
document.getElementById('fpv-altitude').addEventListener('click', (e) => {
  const high = fpv.toggleAltitude();
  e.target.textContent = high ? 'На землю' : 'Над кронами';
});
document.getElementById('fpv-atmosphere').addEventListener('click', (e) => {
  const twilight = fpv.toggleAtmosphere();
  e.target.textContent = twilight ? 'Утро' : 'Сумерки';
});

// Keyboard shortcuts
window.addEventListener('keydown', (e) => {
  const inInput = ['INPUT', 'TEXTAREA', 'SELECT'].includes(document.activeElement?.tagName);
  if (e.key === '/' && !inInput) {
    e.preventDefault();
    els.searchInput.focus();
    els.searchInput.select();
  } else if (e.key === 'Escape') {
    if (inInput) {
      els.searchInput.blur();
    } else {
      els.inspector.classList.add('hidden');
    }
  } else if (!inInput && !e.metaKey && !e.ctrlKey && !e.altKey) {
    if (e.key === '1') switchMode('table');
    if (e.key === '2') switchMode('thicket');
    if (e.key === '3') switchMode('fpv');
  }
});

window.addEventListener('resize', () => {
  if (state.mode === 'thicket') thicket.resize();
  if (state.mode === 'fpv') fpv.resize();
});

pollStatus();

// Auto-Organize Dry-Run Modal
const orgModal = document.getElementById('org-modal');
const orgStats = document.getElementById('org-stats');
const orgFolders = document.getElementById('org-folders');
const orgFeedback = document.getElementById('org-feedback');
const orgUndoBtn = document.getElementById('org-undo');
const orgApplyBtn = document.getElementById('org-apply');
let currentPlan = null;

function showFeedback(message) {
  orgFeedback.textContent = message;
  orgFeedback.classList.remove('hidden');
}

document.getElementById('insp-topics-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const id = state.selectedId;
  if (!id) return;
  const input = document.getElementById('insp-topics-input');
  const status = document.getElementById('insp-topics-status');
  const submit = event.currentTarget.querySelector('button');
  submit.disabled = true;
  try {
    const response = await fetch(`api/file/${id}/topics`, {
      method:'POST', headers:{'Content-Type':'application/json'},
      body:JSON.stringify({topics:input.value.split(',').map((name) => name.trim()).filter(Boolean)}),
    });
    if (!response.ok) throw new Error(await response.text());
    const value = await response.json();
    if (id === state.selectedId) {
      input.value = value.topics.join(', ');
      status.textContent = 'Темы сохранены.';
      status.hidden = false;
    }
    await loadForest();
    if (state.manualTopic && !state.forest?.manual_topics?.some((topic) => topic.key === state.manualTopic)) state.manualTopic = '';
    renderTopicsAndHints();
    await runSearch();
    resetRegistry();
    void pollStatus();
  } catch (error) {
    if (id === state.selectedId) {
      status.textContent = error.message || 'Не удалось сохранить темы.';
      status.hidden = false;
    }
  } finally { submit.disabled = false; }
});

async function readJson(url, options) {
  const response = await fetch(url, options);
  if (!response.ok) throw new Error(await response.text() || 'Не удалось получить ответ');
  return response.json();
}

async function openOrganizeModal() {
  orgModal.classList.remove('hidden');
  orgFeedback.classList.add('hidden');
  await refreshPlan();
}

async function refreshPlan() {
  currentPlan = null;
  orgApplyBtn.disabled = true;
  orgUndoBtn.classList.add('hidden');
  orgStats.textContent = '';
  orgFolders.textContent = 'Строим план раскладки…';
  let plan;
  try {
    plan = await readJson('api/organize/plan');
  } catch (error) {
    orgFolders.textContent = error.message;
    return;
  }
  currentPlan = plan;
  orgApplyBtn.disabled = !plan.total_files;

  orgStats.innerHTML = `
    <div class="org-stat"><span>Всего файлов</span><strong>${plan.total_files.toLocaleString('ru-RU')}</strong></div>
    <div class="org-stat"><span>Смысловых папок</span><strong>${plan.folders.filter((f) => !f.is_dup_bucket).length}</strong></div>
    <div class="org-stat"><span>Дубликаты в карантин</span><strong>${plan.dup_files.toLocaleString('ru-RU')} · ${fmtBytes(plan.dup_wasted_bytes)}</strong></div>
  `;

  if (plan.legacy_journal) {
    const note = document.createElement('p');
    note.textContent = 'Рядом с индексом есть прежний undo.json. Для старых операций сверьте указанные в нём пути вручную.';
    orgStats.appendChild(note);
  }

  orgUndoBtn.classList.toggle('hidden', !plan.can_undo);

  orgFolders.innerHTML = plan.folders.map((f) => {
    const samples = f.sample_items.slice(0, 5).map((s) =>
      `<div>${escapeHtml(s.from_rel)}<span class="arrow">→</span><strong>${escapeHtml(s.to_rel)}</strong></div>`
    ).join('');
    const more = f.count > 5 ? `<div style="opacity:0.7">… и ещё ${(f.count - 5).toLocaleString('ru-RU')} файлов</div>` : '';
    return `<div class="org-folder-card ${f.is_dup_bucket ? 'dup' : ''}">
      <div class="org-folder-head">
        <label class="org-folder-left">
          <input type="checkbox" class="org-check" value="${escapeHtml(f.folder_name)}" checked />
          <strong>${escapeHtml(f.folder_name)}</strong>
        </label>
        <span class="org-folder-meta">${f.count.toLocaleString('ru-RU')} файлов · ${fmtBytes(f.total_size)}</span>
      </div>
      <div class="org-samples">${samples}${more}</div>
    </div>`;
  }).join('');
}

document.getElementById('organize-open').addEventListener('click', openOrganizeModal);
document.getElementById('org-close').addEventListener('click', () => orgModal.classList.add('hidden'));
document.getElementById('org-cancel').addEventListener('click', () => orgModal.classList.add('hidden'));

orgApplyBtn.addEventListener('click', async () => {
  if (!currentPlan) return;
  const checked = Array.from(orgFolders.querySelectorAll('.org-check:checked')).map((c) => c.value);
  if (!checked.length) return;
  const mode = document.querySelector('input[name="org-mode"]:checked')?.value || 'copy';

  orgApplyBtn.disabled = true;
  orgApplyBtn.textContent = 'Применяем…';
  try {
    const data = await readJson('api/organize/apply', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        revision: currentPlan.revision,
        mode,
        target_root: currentPlan.default_target_root,
        include_folders: checked,
      }),
    });
    showFeedback(`${data.mode === 'move' ? 'Перемещено' : 'Скопировано'} файлов: ${data.applied}. Пропущено: ${data.skipped}. Ошибок: ${data.errors}.`);
  } catch (error) {
    showFeedback(error.message);
  } finally {
    await refreshPlan();
    orgApplyBtn.textContent = 'Применить выбранные папки';
  }
});

orgUndoBtn.addEventListener('click', async () => {
  orgUndoBtn.disabled = true;
  try {
    if (!currentPlan) return;
    const data = await readJson('api/organize/undo', {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({revision: currentPlan.revision}),
    });
    showFeedback(`Отменено: ${data.restored}.` + (data.errors
      ? ` Требуют проверки: ${data.errors}. Записи сохранены для повторной отмены. ${data.conflicts.slice(0, 3).join('; ')}` : ''));
  } catch (error) {
    showFeedback(error.message);
  } finally {
    await refreshPlan();
    orgUndoBtn.disabled = false;
  }
});

if (els.groupSelect) {
  els.groupSelect.value = state.groupBy;
  els.groupSelect.addEventListener('change', (e) => {
    state.groupBy = e.target.value;
    renderTable(state.hits);
  });
}

if (els.verToggle) {
  els.verToggle.addEventListener('click', () => {
    state.onlyVersions = !state.onlyVersions;
    els.verToggle.classList.toggle('active', state.onlyVersions);
    runSearch();
  });
}

// Live 4-stage Indexing Pipeline Panel
const indexPanel = document.getElementById('index-panel');
const indexSummary = document.getElementById('index-summary');
let userToggledIndexPanel = false;

function fmtSec(ms) {
  if (!ms) return '';
  return ms < 1000 ? `${ms} мс` : `${(ms / 1000).toFixed(1)} с`;
}

function setStage(idPrefix, pct, label, statusClass) {
  const card = document.getElementById(`stage-${idPrefix}`);
  const val = document.getElementById(`stage-${idPrefix}-val`);
  const fill = document.getElementById(`stage-${idPrefix}-fill`);
  if (!card || !val || !fill) return;
  card.className = `stage-card ${statusClass}`;
  val.textContent = label;
  fill.style.width = `${Math.max(0, Math.min(100, pct))}%`;
}

function renderIndexPanel(st) {
  if (!indexPanel) return;

  const sizeStr = fmtBytes(st.total_size || 0);
  const vecStr = st.vec_bytes ? ` · нейро-индекс int8: ${fmtBytes(st.vec_bytes)}` : '';
  indexSummary.textContent = `${st.root} · ${(st.total_files || 0).toLocaleString('ru-RU')} файлов (${sizeStr})${vecStr}`;

  // 1. Scan
  const scanDone = st.phase !== 'scanning' && st.total_files > 0;
  setStage(
    'scan',
    scanDone ? 100 : 25,
    scanDone ? `${st.total_files.toLocaleString('ru-RU')} · ${fmtSec(st.scan_ms)}` : 'Обход…',
    scanDone ? 'done' : 'active'
  );

  // 2. Text & CAD
  const tTot = st.text_total || 0;
  const tDone = st.text_extracted || 0;
  const tPct = tTot > 0 ? Math.round((tDone / tTot) * 100) : (scanDone ? 100 : 0);
  const tState = st.phase === 'extracting' ? 'active' : (tDone >= tTot && scanDone ? 'done' : '');
  setStage(
    'text',
    tPct,
    tTot > 0 ? `${tDone.toLocaleString('ru-RU')} / ${tTot.toLocaleString('ru-RU')}${tState === 'done' && st.extract_ms ? ' · ' + fmtSec(st.extract_ms) : ''}` : 'Нет файлов',
    tState
  );

  // 3. OCR
  const oTot = st.ocr_total || 0;
  const oDone = st.ocr_done || 0;
  const oPct = oTot > 0 ? Math.round((oDone / oTot) * 100) : (tState === 'done' ? 100 : 0);
  const oState = st.phase === 'ocr' ? 'active' : (oDone >= oTot && tState === 'done' ? 'done' : '');
  setStage(
    'ocr',
    oPct,
    oTot > 0 ? `${oDone.toLocaleString('ru-RU')} / ${oTot.toLocaleString('ru-RU')}${oState === 'done' && st.ocr_ms ? ' · ' + fmtSec(st.ocr_ms) : ''}` : 'Нет изображений',
    oState
  );

  // 4. Neural int8
  const nTot = st.neural_total || st.total_files || 0;
  const nDone = st.neural_done || 0;
  const nPct = nTot > 0 ? Math.round((nDone / nTot) * 100) : 0;
  const nState = st.phase === 'embedding' ? 'active' : (st.phase === 'ready' && nDone > 0 ? 'done' : '');
  setStage(
    'neural',
    nPct,
    nTot > 0 ? `${nDone.toLocaleString('ru-RU')} / ${nTot.toLocaleString('ru-RU')}${st.vec_bytes ? ' · ' + fmtBytes(st.vec_bytes) : ''}` : 'Ожидание',
    nState
  );
}

els.statusPill.addEventListener('click', () => {
  userToggledIndexPanel = true;
  indexPanel.classList.toggle('hidden');
});
document.getElementById('index-hide')?.addEventListener('click', () => {
  userToggledIndexPanel = true;
  indexPanel.classList.add('hidden');
});
document.getElementById('index-reindex')?.addEventListener('click', async () => {
  invalidateSearch();
  const res = await fetch('api/reindex', { method: 'POST' });
  if (!res.ok) return;
  resetRegistry();
  userToggledIndexPanel = false;
  indexPanel.classList.remove('hidden');
  state.selectedId = null;
  state.selectedFile = null;
  els.inspector.classList.add('hidden');
  state.forestLoaded = false;
  lastPhase = '';
  pollStatus();
});

// Table column sorting & size/date filters
document.querySelectorAll('.results-table thead th.sortable').forEach((th) => {
  th.addEventListener('click', () => {
    const col = th.dataset.sort;
    state.userSort = true;
    if (state.sortBy === col) {
      state.sortDir = state.sortDir === 'desc' ? 'asc' : 'desc';
    } else {
      state.sortBy = col;
      state.sortDir = (col === 'name' || col === 'grove') ? 'asc' : 'desc';
    }
    document.querySelectorAll('.results-table thead th.sortable').forEach((el) => {
      const isCur = el.dataset.sort === state.sortBy;
      el.classList.toggle('active-sort', isCur);
      const ind = el.querySelector('.sort-ind');
      if (ind) ind.textContent = isCur ? (state.sortDir === 'asc' ? '▲' : '▼') : '';
    });
    renderTable(state.hits);
  });
});

if (els.sizeFilter) {
  els.sizeFilter.addEventListener('change', (e) => {
    state.minSize = Number(e.target.value) || 0;
    runSearch();
  });
}

if (els.dateFilter) {
  els.dateFilter.addEventListener('change', (e) => {
    state.dateFilter = e.target.value || 'all';
    runSearch();
  });
}

// Folder & Subfolder Tree Sidebar + "+ Папка" modal prompt
const folderTreeEl = document.getElementById('folder-tree');
const sidebarClearBtn = document.getElementById('sidebar-clear');

function renderFolderTree() {
  if (!folderTreeEl) return;
  const groves = state.forest?.groves || [];
  // The folder tree covers the full catalog, including paths outside the first page.
  const subCounts = new Map();
  for (const tree of state.forest?.trees || []) {
    const dir = (tree.dir || '').replaceAll('\\', '/');
    if (dir && dir !== tree.g && dir.includes('/')) {
      const key = dir;
      subCounts.set(key, (subCounts.get(key) || 0) + 1);
    }
  }

  const out = [];
  const allAct = !state.grove && !state.subfolder ? 'active' : '';
  out.push(`<button class="ft-node ${allAct}" data-grove="" data-sub=""><span class="ft-name">Все папки</span><span class="ft-cnt">${(state.forest?.trees?.length || 0).toLocaleString('ru-RU')}</span></button>`);

  for (const g of groves) {
    const gAct = state.grove === g.label && !state.subfolder ? 'active' : '';
    out.push(`<button class="ft-node ${gAct}" data-grove="${escapeHtml(g.label)}" data-sub="" title="${escapeHtml(g.label)}"><span class="ft-name">${escapeHtml(g.label)}</span><span class="ft-cnt">${g.count.toLocaleString('ru-RU')}</span></button>`);

    // Show nested subfolders under the active grove (or top subfolders)
    if (state.grove === g.label || groves.length <= 6) {
      const subs = Array.from(subCounts.entries())
        .filter(([p]) => p.startsWith(g.label + '/'))
        .sort((a, b) => b[1] - a[1]);
      for (const [subPath, cnt] of subs) {
        const shortSub = subPath.slice(g.label.length + 1);
        const sAct = state.subfolder === subPath ? 'active' : '';
        out.push(`<button class="ft-node sub ${sAct}" data-grove="${escapeHtml(g.label)}" data-sub="${escapeHtml(subPath)}" title="${escapeHtml(subPath)}"><span class="ft-name">↳ ${escapeHtml(shortSub)}</span><span class="ft-cnt">${cnt}</span></button>`);
      }
    }
  }

  folderTreeEl.innerHTML = out.join('');
  if (sidebarClearBtn) {
    sidebarClearBtn.classList.toggle('hidden', !state.grove && !state.subfolder);
  }
}

if (folderTreeEl) {
  folderTreeEl.addEventListener('click', (e) => {
    const btn = e.target.closest('button.ft-node');
    if (!btn) return;
    state.grove = btn.dataset.grove || '';
    state.subfolder = btn.dataset.sub || '';
    els.groveSelect.value = state.grove;
    runSearch().then(renderFolderTree);
  });
}

if (sidebarClearBtn) {
  sidebarClearBtn.addEventListener('click', () => {
    state.grove = '';
    state.subfolder = '';
    els.groveSelect.value = '';
    runSearch().then(renderFolderTree);
  });
}

const folderDialog = document.getElementById('folder-dialog');
const folderPath = document.getElementById('folder-path');
function showFolderError() {
  if (!folderDialog.open) folderDialog.showModal();
  document.getElementById('folder-error').textContent = 'Не удалось открыть папку. Проверьте путь и доступ.';
}
async function openFolder(path) {
  invalidateSearch();
  const res = await fetch('api/add-root', {
    method: 'POST', headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ path }),
  });
  if (!res.ok) throw new Error('folder');
  resetRegistry();
  state.selectedFile = null;
  state.selectedId = null;
  state.forestLoaded = false;
  state.forest = null;
  state.grove = state.subfolder = state.species = state.topic = '';
  state.manualTopic = '';
  state.onlyDups = false;
  state.hits = [];
  renderTable([]);
  els.dupToggle.classList.remove('active');
  els.inspector.classList.add('hidden');
  currentPlan = null;
  orgModal.classList.add('hidden');
  lastPhase = '';
  await pollStatus();
}
document.getElementById('empty-folder-btn').onclick = () => document.getElementById('add-folder-btn').click();
document.getElementById('add-folder-btn').addEventListener('click', async () => {
  const pick = window.__TAURI__?.core?.invoke;
  document.getElementById('folder-error').textContent = '';
  if (pick) {
    try {
      const path = await pick('pick_folder', { initial: els.rootSelect.value || null });
      if (path) await openFolder(path);
      return;
    } catch { /* Browser and non-Windows builds accept an explicit path. */ }
  }
  folderPath.value = '';
  folderDialog.showModal();
  folderPath.focus();
});
document.getElementById('folder-cancel').onclick = () => folderDialog.close();
document.getElementById('folder-form').onsubmit = async event => {
  event.preventDefault();
  try { await openFolder(folderPath.value.trim()); folderDialog.close(); }
  catch { showFolderError(); }
};

// Hook folder tree refresh after search/forest load
const _origRenderTable = renderTable;
renderTable = function wrappedRenderTable(hits) {
  _origRenderTable(hits);
  renderFolderTree();
};

// Semantic Topics ("Темы и смыслы") filter + Smart Search Suggestion Chips
const topicListEl = document.getElementById('topic-list');
const topicClearBtn = document.getElementById('topic-clear');
const topicRename = document.getElementById('topic-rename');
const topicRenameName = document.getElementById('topic-rename-name');
const searchHintsEl = document.getElementById('search-hints');

function renderTopicsAndHints() {
  const sgroves = state.forest?.semantic_groves || [];
  const manual = state.forest?.manual_topics || [];
  if (topicListEl) {
    if (!sgroves.length && !manual.length) {
      topicListEl.innerHTML = '<div style="padding:6px 8px;font-size:11.5px;color:var(--forest-muted)">Темы появятся после индексации…</div>';
    } else {
      const personal = manual.map((g) =>
        `<button class="ft-node topic ${state.manualTopic === g.key ? 'active' : ''}" data-manual-topic="${escapeHtml(g.key)}"><span class="ft-name">${escapeHtml(g.label)}</span><span class="ft-cnt">${g.count.toLocaleString('ru-RU')}</span></button>`
      ).join('');
      topicListEl.innerHTML = personal + sgroves.map((g) => {
        const act = state.topic === g.label ? 'active' : '';
        return `<button class="ft-node topic ${act}" data-topic="${escapeHtml(g.label)}" title="Фильтр по теме: ${escapeHtml(g.label)}"><span class="ft-name">✦ ${escapeHtml(g.label)}</span><span class="ft-cnt">${g.count.toLocaleString('ru-RU')}</span></button>`;
      }).join('');
    }
    topicClearBtn?.classList.toggle('hidden', !state.topic && !state.manualTopic);
  }
  const activeTopic = manual.find((topic) => topic.key === state.manualTopic);
  topicRename.hidden = !activeTopic;
  if (activeTopic && topicRenameName.dataset.key !== activeTopic.key) {
    topicRenameName.value = activeTopic.label;
    topicRenameName.dataset.key = activeTopic.key;
    document.getElementById('topic-rename-status').hidden = true;
  } else if (!activeTopic) {
    topicRenameName.dataset.key = '';
  }

  if (searchHintsEl) {
    const words = [];
    for (const g of sgroves.slice(0, 6)) {
      for (const part of g.label.split(' · ')) {
        const clean = part.trim();
        if (clean.length >= 3 && !words.includes(clean)) words.push(clean);
      }
    }
    const defaults = ['ЭЦП', 'план', 'договор', 'смета', 'схема'];
    for (const w of defaults) {
      if (words.length < 9 && !words.includes(w)) words.push(w);
    }
    searchHintsEl.innerHTML = `<span>Подсказки:</span>` + words.slice(0, 9).map((w) =>
      `<button type="button" class="hint-chip" data-hint="${escapeHtml(w)}">${escapeHtml(w)}</button>`
    ).join('');
  }
}

topicRename.addEventListener('submit', async (event) => {
  event.preventDefault();
  const key = state.manualTopic;
  if (!key) return;
  const status = document.getElementById('topic-rename-status');
  const submit = topicRename.querySelector('button');
  submit.disabled = true;
  try {
    const response = await fetch('api/topics/rename', {
      method:'POST', headers:{'Content-Type':'application/json'},
      body:JSON.stringify({key,label:topicRenameName.value}),
    });
    if (!response.ok) throw new Error(await response.text());
    const result = await response.json();
    if (state.manualTopic === key) state.manualTopic = result.key;
    await loadForest();
    renderTopicsAndHints();
    await runSearch();
    if (state.selectedId) await loadInspector(state.selectedId);
    resetRegistry();
    void pollStatus();
  } catch (error) {
    if (state.manualTopic !== key) return;
    status.textContent = error.message || 'Не удалось переименовать тему.';
    status.hidden = false;
  } finally { submit.disabled = false; }
});

function syncTopicVisualFilter() {
  const filtered = applyTableFiltersAndSort(state.hits);
  const isFiltered = Boolean(
    state.query.trim() || state.species || state.grove || state.subfolder || state.topic || state.manualTopic || state.onlyDups || state.onlyVersions || state.minSize > 0 || state.dateFilter !== 'all'
  );
  thicket.setSearchHits(filtered, isFiltered);
  fpv.setSearchHits(filtered, isFiltered);
}

if (topicListEl) {
  topicListEl.addEventListener('click', (e) => {
    const btn = e.target.closest('button[data-topic],button[data-manual-topic]');
    if (!btn) return;
    const t = btn.dataset.topic || '';
    state.topic = state.topic === t ? '' : t;
    const manual = btn.dataset.manualTopic || '';
    state.manualTopic = state.manualTopic === manual ? '' : manual;
    runSearch();
    syncTopicVisualFilter();
    renderTopicsAndHints();
  });
}

if (topicClearBtn) {
  topicClearBtn.addEventListener('click', () => {
    state.topic = '';
    state.manualTopic = '';
    runSearch();
    syncTopicVisualFilter();
    renderTopicsAndHints();
  });
}

if (searchHintsEl) {
  searchHintsEl.addEventListener('click', (e) => {
    const btn = e.target.closest('button[data-hint]');
    if (!btn) return;
    state.query = btn.dataset.hint;
    els.searchInput.value = state.query;
    runSearch();
  });
}

const _prevRenderTableForTopics = renderTable;
renderTable = function wrappedWithTopics(hits) {
  _prevRenderTableForTopics(hits);
  renderTopicsAndHints();
  syncTopicVisualFilter();
};

// Unified LES RAG navigation & dataset bridge
function resolveLesBaseUrl(configuredUrl) {
  if (embedded) return location.origin;
  const raw = (configuredUrl || '').trim().replace(/\/+$/, '');
  const curHost = window.location.hostname || '127.0.0.1';
  const curProto = window.location.protocol || 'http:';
  const isLocalHost = (h) => h === '127.0.0.1' || h === 'localhost' || h === '::1';
  if (!raw) {
    return `${curProto}//${curHost}:8765`;
  }
  try {
    const parsed = new URL(raw);
    // If configured URL is loopback but user opened Forest via LAN/ZeroTier IP,
    // rewrite host to match the current browser hostname so links work remotely.
    if (isLocalHost(parsed.hostname) && !isLocalHost(curHost)) {
      const portPart = parsed.port ? `:${parsed.port}` : '';
      return `${curProto}//${curHost}${portPart}`;
    }
    return parsed.origin;
  } catch (_) {
    return `${curProto}//${curHost}:8765`;
  }
}

function applyLesRoutes(baseUrl) {
  window.__lesBaseUrl = baseUrl;
  document.querySelectorAll('[data-les-route]').forEach((a) => {
    const route = a.getAttribute('data-les-route') || '/app/';
    a.setAttribute('href', `${baseUrl}${route}`);
  });
  updateChatBridgeLink();
}

function updateChatBridgeLink() {
  const btn = document.getElementById('insp-ask-chat');
  if (!btn) return;
  const base = window.__lesBaseUrl || resolveLesBaseUrl('');
  if (embedded && state.selectedFile) {
    btn.href = '/app/?folder_file=' + encodeURIComponent(state.selectedFile.id);
    return;
  }
  const params = new URLSearchParams();
  if (state.selectedFile) {
    params.set('forest_file', state.selectedFile.rel_path || state.selectedFile.name || '');
    params.set('forest_name', state.selectedFile.name || '');
    if (state.selectedFile.path) params.set('forest_path', state.selectedFile.path);
    if (state.selectedFile.hash) params.set('forest_hash', state.selectedFile.hash);
  }
  if (state.activeTopic) {
    params.set('forest_topic', state.activeTopic);
  }
  if (state.folderPrefix) {
    params.set('forest_folder', state.folderPrefix);
  }
  if (state.query && state.query.trim()) {
    params.set('forest_query', state.query.trim());
  }
  const qs = params.toString();
  btn.setAttribute('href', qs ? `${base}/app/?${qs}` : `${base}/app/`);
}

// Collapsible filter bar toggle (calm LES Light style)
const filtersToggle = document.getElementById('filters-toggle');
const filterbarEl = document.getElementById('filterbar');
if (filtersToggle && filterbarEl) {
  filtersToggle.addEventListener('click', () => {
    const isHidden = filterbarEl.classList.toggle('hidden');
    filtersToggle.setAttribute('aria-expanded', String(!isHidden));
    filtersToggle.classList.toggle('active', !isHidden);
  });
}

applyLesRoutes(resolveLesBaseUrl(''));

async function loadRagContext() {
  try {
    const res = await fetch('api/rag/context');
    if (!res.ok) return;
    const ctx = await res.json();
    const base = resolveLesBaseUrl(ctx.les_url);
    applyLesRoutes(base);

    const sec = document.getElementById('rag-datasets-section');
    const list = document.getElementById('rag-datasets-list');
    if (!sec || !list) return;
    const datasets = Array.isArray(ctx.datasets) ? ctx.datasets : [];
    if (!datasets.length) {
      sec.classList.add('hidden');
      return;
    }
    sec.classList.remove('hidden');
    list.innerHTML = datasets.map((ds) => {
      const counts = `${ds.document_count} док. · ${ds.chunk_count} фрагм.`;
      const params = new URLSearchParams({ dataset: ds.id });
      if (state.query.trim()) params.set('q', state.query.trim());
      const page = base + '/qdrant-visualizer/search.html';
      return `<a class="nav-dataset-btn" href="${escapeHtml(page)}?${escapeHtml(params.toString())}"><strong>${escapeHtml(ds.name)}</strong><span>${escapeHtml(counts)}</span></a>`;
    }).join('');

  } catch (_) {
    // Graceful standalone mode when LES RAG catalog is not present
  }
}

const mobileNavBtn = document.getElementById('mobile-nav-btn');
const lesNav = document.getElementById('les-nav');
if (mobileNavBtn && lesNav) {
  mobileNavBtn.addEventListener('click', () => {
    const open = lesNav.classList.toggle('mobile-open');
    mobileNavBtn.setAttribute('aria-expanded', String(open));
  });
  window.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && lesNav.classList.contains('mobile-open')) {
      lesNav.classList.remove('mobile-open');
      mobileNavBtn.setAttribute('aria-expanded', 'false');
    }
  });
}

if (embedded) {
  state.query = searchLink.get('q') || '';
  if (state.query) {
    els.searchInput.value = state.query;
    scheduleSearch();
  }
} else {
  void loadRagContext();
}

// Opt-in full semantic index toggle
const semanticEnableBtn = document.getElementById('semantic-enable-btn');
if (semanticEnableBtn) {
  semanticEnableBtn.addEventListener('click', async () => {
    semanticEnableBtn.disabled = true;
    const lbl = document.getElementById('semantic-state-label');
    if (lbl) lbl.textContent = 'Запуск смыслового индекса…';
    await fetch('api/semantic/enable', { method: 'POST' });
    pollStatus();
  });
}

// Direct question on selected file (works even for non-Qdrant / unindexed files)
const inspAskForm = document.getElementById('insp-ask-form');
const inspAskInput = document.getElementById('insp-ask-input');
const inspAskResult = document.getElementById('insp-ask-result');
const inspAskSubmit = document.getElementById('insp-ask-submit');

function renderEngineeringExcerpt(excerpt) {
  const title = excerpt.title ? `<h4>${escapeHtml(excerpt.title)}</h4>` : '';
  const fields = excerpt.fields.length
    ? `<dl>${excerpt.fields.map(({ label, value }) =>
      `<dt>${escapeHtml(label)}</dt><dd>${escapeHtml(value)}</dd>`).join('')}</dl>`
    : '';
  return `<ul class="ask-citations"><li class="engineering-excerpt">
    <strong>Фрагмент из оригинала</strong>${title}${fields}
    <details><summary>Подробности</summary><p>${escapeHtml(excerpt.raw)}</p></details>
  </li></ul>`;
}
const ASK_DRAFT_KEY = 'les.forest.ask.draft';
if (inspAskInput) {
  try {
    const saved = sessionStorage.getItem(ASK_DRAFT_KEY);
    if (saved) inspAskInput.value = saved;
  } catch (_) {}
  inspAskInput.addEventListener('input', () => {
    try { sessionStorage.setItem(ASK_DRAFT_KEY, inspAskInput.value); } catch (_) {}
  });
}
if (inspAskForm && inspAskInput && inspAskResult && inspAskSubmit) {
  inspAskForm.addEventListener('submit', async (e) => {
    e.preventDefault();
    const id = state.selectedId;
    const q = inspAskInput.value.trim();
    if (!id || !q) return;
    inspAskSubmit.disabled = true;
    inspAskSubmit.textContent = 'Читаю…';
    inspAskResult.classList.remove('hidden');
    inspAskResult.innerHTML = '<p class="muted">Читаю выбранный оригинал и подбираю цитаты…</p>';
    try {
      const res = await fetch(`api/file/${id}/ask`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ question: q }),
      });
      if (state.selectedId !== id) return;
      if (!res.ok) {
        inspAskResult.innerHTML = `<p class="muted">${escapeHtml(await res.text() || 'Не удалось прочитать файл')}</p>`;
        return;
      }
      const data = await res.json();
      if (state.selectedId !== id) return;
      const parts = [];
      if (data.source_changed) {
        parts.push('<p class="ask-coverage">Оригинал изменился после обхода. Цитаты из текущей версии.</p>');
      }
      if (data.answer) {
        parts.push(`<div class="ask-answer">${escapeHtml(data.answer)}</div>`);
      } else if (!embedded) {
        parts.push('<p class="muted">Локальная модель ответа не запущена — показаны найденные цитаты из оригинала:</p>');
      }
      if (data.coverage_note) {
        parts.push(`<p class="ask-coverage">${escapeHtml(data.coverage_note)}</p>`);
      }
      if (data.engineering_excerpt) parts.push(renderEngineeringExcerpt(data.engineering_excerpt));
      if (Array.isArray(data.citations) && data.citations.length) {
        const citations = '<ul class="ask-citations">' + data.citations.map((c) => {
          const label = escapeHtml(c.locator);
          let location = label;
          if (/^[a-f0-9]{64}$/.test(data.source_sha256)) {
            const raw = `api/file/${id}/raw?sha256=${data.source_sha256}`;
            if (Number.isSafeInteger(c.page) && c.page > 0) {
              location = `<a href="${raw}#page=${c.page}" target="_blank" rel="noopener">${label}</a>`;
            } else if (Number.isSafeInteger(c.archive_member) && c.archive_member >= 0) {
              location = `<a href="${raw}&amp;member=${c.archive_member}">${label}</a>`;
            } else if (c.section_address) {
              location = '<a href="' + raw + '&amp;attachment=true">' + label + '</a>'
                + ` <small>${escapeHtml(c.section_address)}</small>`;
            }
          }
          return `<li><strong>[${c.index}] ${location}</strong><p>${escapeHtml(c.text)}</p></li>`;
        }).join('') + '</ul>';
        parts.push(data.engineering_excerpt
          ? `<details class="ask-details"><summary>Все цитаты</summary>${citations}</details>`
          : citations);
      }
      inspAskResult.innerHTML = parts.join('');
    } finally {
      inspAskSubmit.disabled = false;
      inspAskSubmit.textContent = embedded ? 'Найти' : 'Спросить';
    }
  });
}
