import { element, indexPreview, originalLink, passageCard, request, sourceTool } from './index-preview.js';

const byId = id => document.getElementById(id);
const form = byId('lab-form');
const resultsSection = byId('indexed-results');
const folderHeading = byId('folder-results-heading');
const input = byId('lab-question');
const status = byId('lab-status');
const results = byId('lab-results');
const more = byId('lab-more');
const nameById = new Map();
const groups = new Map();

function basename(name) {
  return String(name || 'Документ').split(/[\\/]/).at(-1);
}

function appendFile(file) {
  const key = JSON.stringify([file.dataset_id, file.id]);
  if (groups.has(key)) return groups.get(key);
  const card = element('article', undefined, 'lab-hit');
  card.append(element('h2', basename(file.file_name)));
  const datasetName = nameById.get(file.dataset_id);
  if (datasetName) card.append(element('p', datasetName, 'lab-dataset'));
  const path = String(file.file_name || '');
  if (path !== basename(path)) card.append(element('p', path, 'lab-location'));
  if (file.status && file.status !== 'INDEXED') {
    card.append(element('p', file.status === 'ERROR' ? 'Файл найден. Индексация завершилась ошибкой.' : 'Файл найден. Индексация ещё не завершена.', 'lab-location'));
  }
  const snippets = element('ul', undefined, 'knowledge-passages');
  card.append(snippets);
  const extra = element('details', undefined, 'index-preview');
  const extraLabel = element('summary');
  const extraSnippets = element('ul', undefined, 'knowledge-passages');
  extra.append(extraLabel, extraSnippets);
  extra.hidden = true;
  card.append(extra);
  if (file.id) {
    if ((document.body.dataset.nativeForest || !form) && file.dataset_id) {
      const chat = element('a', 'Спросить по документу');
      chat.href = '/app/?' + new URLSearchParams({document: file.id, dataset: file.dataset_id});
      card.append(chat);
    }
    const original = originalLink({ doc_id: file.id, dataset_id: file.dataset_id, doc_name: file.file_name }, 'Открыть оригинал');
    if (original) card.append(original);
    card.append(indexPreview({ docId: file.id, datasetId: file.dataset_id, sha: file.source_sha256, count: file.chunk_count }));
  }
  results.append(card);
  const group = { snippets, extra, extraLabel, extraSnippets, count: 0 };
  groups.set(key, group);
  return group;
}

function appendPassage(passage, query) {
  const source = passage.source || {};
  const group = appendFile({ id: source.doc_id, dataset_id: source.dataset_id, file_name: source.doc_name, source_sha256: source.source_sha256 });
  const card = passageCard(passage, query);
  if (group.count++ === 0) {
    group.snippets.append(card);
  } else {
    group.extraSnippets.append(card);
    group.extraLabel.textContent = 'Другие совпадения · ' + (group.count - 1);
    group.extra.hidden = false;
  }
}

export async function searchLibrary(query, signal, linkedDataset) {
  const options = { signal: AbortSignal.any([signal, AbortSignal.timeout(45000)]) };
  groups.clear();
  results.replaceChildren();
  more.hidden = true;
  resultsSection.hidden = true;
  if (folderHeading) folderHeading.hidden = true;
  const [library, config] = await Promise.all([
    request('/api/light/library', options),
    request('/api/light/frontend', options).catch(() => ({})),
  ]);
  if (signal.aborted) return;
  if (!library.datasets?.length) {
    if (status) status.textContent = 'В библиотеке пока нет наборов.';
    return;
  }
  nameById.clear();
  for (const item of library.datasets) nameById.set(item.id, item.name || item.id);
  const datasetId = nameById.has(linkedDataset) ? linkedDataset : null;
  byId('indexed-results-title').textContent = datasetId
    ? 'В наборе «' + nameById.get(datasetId) + '»'
    : 'В наборах ЛЕС';
  const cursors = [{ view: 'documents' }];
  if (config.indexed_attachments && library.datasets.some(item =>
    (!datasetId || item.id === datasetId) && item.chunk_count > 0)) {
    cursors.push({ view: 'passages' });
  }

  async function loadPage() {
    more.hidden = true;
    if (status) status.textContent = 'Ищем…';
    let failed = false;
    await Promise.allSettled(cursors.filter(cursor => !cursor.done).map(async cursor => {
      try {
        const { result } = await sourceTool('search_sources', {
          q: query, view: cursor.view, limit: 6, max_chars: 9600,
          ...(datasetId ? { dataset_id: datasetId } : {}),
          ...(cursor.offset ? { offset: cursor.offset } : {}),
          ...(cursor.revision ? { index_revision: cursor.revision } : {}),
        }, { signal: AbortSignal.any([signal, AbortSignal.timeout(45000)]) });
        if (signal.aborted) return;
        for (const file of result.documents || []) appendFile(file);
        for (const passage of result.passages || []) appendPassage(passage, query);
        cursor.offset = result.next_offset;
        cursor.revision = result.index_revision;
        cursor.done = cursor.offset == null;
        resultsSection.hidden = groups.size === 0;
        if (folderHeading) folderHeading.hidden = resultsSection.hidden;
      } catch {
        failed = true;
        cursor.done = true;
      }
    }));
    if (signal.aborted) return;
    more.hidden = !cursors.some(cursor => !cursor.done);
    if (status) status.textContent = groups.size ? '' : failed
      ? 'Часть поиска по наборам недоступна.'
      : 'Совпадений в наборах нет.';
  }

  more.onclick = () => void loadPage();
  await loadPage();
}

if (form) {
  const params = new URLSearchParams(location.search);
  const dataset = params.get('dataset');
  let active;
  let timer;

  function runSearch() {
    clearTimeout(timer);
    active?.abort();
    const query = input.value.trim();
    if (!query) {
      resultsSection.hidden = true;
      status.textContent = '';
      return;
    }
    active = new AbortController();
    const { signal } = active;
    const link = new URLSearchParams({ q: query });
    if (dataset) link.set('dataset', dataset);
    history.replaceState(null, '', '?' + link);
    void searchLibrary(query, signal, dataset).catch(failure => {
      if (!signal.aborted) status.textContent = failure.message;
    });
  }

  form.addEventListener('submit', event => { event.preventDefault(); runSearch(); });
  input.addEventListener('input', () => {
    active?.abort();
    clearTimeout(timer);
    resultsSection.hidden = true;
    timer = setTimeout(runSearch, 350);
  });
  input.value = params.get('q') || '';
  if (input.value.trim()) runSearch();
}
