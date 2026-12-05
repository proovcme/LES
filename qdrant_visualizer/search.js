import { element, indexPreview, originalLink, passageCard, request, sourceTool } from './index-preview.js';

const byId = id => document.getElementById(id);
const form = byId('lab-form');
const sharedWorkspace = !!byId('indexed-results');
const input = byId('lab-question') || byId('search-input');
const dataset = byId('lab-dataset');
const mode = byId('lab-mode');
const status = byId('lab-status');
const results = byId('lab-results');
const more = byId('lab-more');
const submit = byId('lab-submit');
const nameById = new Map();
const groups = new Map();
let current;
let active;
let emptyCatalog = false;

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
    if ((document.body.dataset.nativeForest || sharedWorkspace) && file.dataset_id) {
      const chat = element('a', 'Спросить по документу');
      chat.href = '/app/?' + new URLSearchParams({document: file.id, dataset: file.dataset_id});
      card.append(chat);
    }
    if (current?.view === 'documents') {
      const original = originalLink({ doc_id: file.id, dataset_id: file.dataset_id, doc_name: file.file_name }, 'Открыть оригинал');
      if (original) card.append(original);
    }
    card.append(indexPreview({ docId: file.id, datasetId: file.dataset_id, sha: file.source_sha256, count: file.chunk_count }));
  }
  results.append(card);
  const group = { snippets, extra, extraLabel, extraSnippets, count: 0 };
  groups.set(key, group);
  return group;
}

async function runSearch(next = false) {
  if (emptyCatalog) return;
  if (!next) {
    const q = input.value.trim();
    if (!q) { status.textContent = 'Введите слово, обозначение или описание.'; return; }
    current = { q, datasetId: dataset.value, view: mode.value, offset: 0, revision: undefined, passages: 0 };
    groups.clear();
    results.replaceChildren();
    const params = new URLSearchParams({ q, view: mode.value });
    if (dataset.value) params.set('dataset', dataset.value);
    if (sharedWorkspace) params.set('source', 'index');
    history.replaceState(null, '', '?' + params);
  }
  const search = current;
  if (!search) return;
  active?.abort();
  const controller = new AbortController();
  active = controller;
  more.hidden = true;
  submit.disabled = true;
  results.setAttribute('aria-busy', 'true');
  status.textContent = 'Ищем…';
  try {
    const { result } = await sourceTool('search_sources', {
      q: search.q, view: search.view, limit: 12, max_chars: 9600,
      ...(search.datasetId ? { dataset_id: search.datasetId } : {}),
      ...(search.offset ? { offset: search.offset } : {}),
      ...(search.revision ? { index_revision: search.revision } : {}),
    }, { signal: AbortSignal.any([controller.signal, AbortSignal.timeout(45000)]) });
    if (controller.signal.aborted) return;
    if (search.view === 'documents') {
      for (const file of result.documents || []) appendFile(file);
      status.textContent = result.total ? 'Найдено файлов: ' + result.total : 'Файлы с таким названием не найдены.';
    } else {
      for (const passage of result.passages || []) {
        const source = passage.source || {};
        const group = appendFile({ id: source.doc_id, dataset_id: source.dataset_id, file_name: source.doc_name, source_sha256: source.source_sha256 });
        const card = passageCard(passage, search.q);
        if (group.count++ === 0) {
          group.snippets.append(card);
        } else {
          group.extraSnippets.append(card);
          group.extraLabel.textContent = 'Другие совпадения · ' + (group.count - 1);
          group.extra.hidden = false;
        }
        search.passages++;
      }
      status.textContent = search.passages
        ? 'Документов: ' + groups.size + ' · фрагментов: ' + search.passages
        : 'Совпадений в индексе не найдено.';
    }
    search.offset = result.next_offset;
    search.revision = result.index_revision;
    more.hidden = search.offset == null;
  } catch (failure) {
    if (controller.signal.aborted) return;
    const changed = failure.code === 'INDEX_CHANGED_DURING_SEARCH';
    status.textContent = changed ? 'Индекс обновился. Запустите поиск ещё раз.' : failure.message;
  } finally {
    if (active === controller) {
      submit.disabled = false;
      results.removeAttribute('aria-busy');
    }
  }
}

form.addEventListener('submit', event => { event.preventDefault(); void runSearch(); });
more.addEventListener('click', () => void runSearch(true));

const params = new URLSearchParams(location.search);
if (!sharedWorkspace || params.has('q')) input.value = params.get('q') || '';
mode.value = params.get('view') === 'documents' ? 'documents' : 'passages';
try {
  const [data, config] = await Promise.all([
    request('/api/light/library'),
    sharedWorkspace ? request('/api/light/frontend') : null,
  ]);
  if (config && !config.indexed_attachments) {
    mode.querySelector('option[value="passages"]').disabled = true;
    mode.value = 'documents';
    byId('index-availability').hidden = false;
  }
  for (const item of data.datasets || []) {
    nameById.set(item.id, item.name || item.id);
    dataset.add(new Option(item.name || item.id, item.id));
  }
  emptyCatalog = !nameById.size;
  if (emptyCatalog) {
    status.textContent = 'В библиотеке пока нет наборов. Подключите папку в разделе «Данные» или выберите «Папка на диске».';
    submit.disabled = true;
  }
  const selected = params.get('dataset');
  if (nameById.has(selected)) dataset.value = selected;
  if (!sharedWorkspace && input.value.trim()) void runSearch();
} catch (failure) {
  status.textContent = failure.message;
}
