export function element(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}

export async function request(path, options = {}) {
  const response = await fetch(path, { signal: AbortSignal.timeout(45000), ...options });
  const body = await response.json().catch(() => ({}));
  if (!response.ok) {
    const error = new Error(typeof body.detail === 'string' ? body.detail : 'Лес не смог получить данные. Попробуйте ещё раз.');
    error.code = body.code;
    throw error;
  }
  return body;
}

export function sourceTool(tool, args, options = {}) {
  return request('/api/rag/sources/call', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ tool, args }),
    ...options,
  });
}

function address(source) {
  const model = source.model_locator;
  const page = source.page ?? source.source_page;
  return [...new Set([
    page ? `Стр. ${page}` : '',
    source.sheet || source.sheet_name,
    (source.row ?? source.row_number) != null ? `Строка ${source.row ?? source.row_number}` : '',
    model?.drawing_sheet?.name,
    model?.dwg_layer?.name,
    model?.native_id ? `Объект ${model.native_id}` : '',
    page || model ? '' : source.section_heading,
  ].filter(Boolean))].join(' · ');
}

export function originalLink(source, label = 'Открыть источник') {
  const target = source.url || (source.doc_id && '/api/documents/by-id/' + encodeURIComponent(source.doc_id) + '/raw');
  if (!target) return null;
  let url;
  try { url = new URL(target, location.href); } catch { return null; }
  if (url.origin !== location.origin || !url.pathname.startsWith('/api/documents/')) return null;
  if (source.dataset_id) url.searchParams.set('dataset_id', source.dataset_id);
  if (source.doc_name) url.searchParams.set('doc_name', source.doc_name);
  if (source.source_sha256) url.searchParams.set('source_sha256', source.source_sha256);
  const sheet = source.sheet || source.sheet_name;
  const row = source.row ?? source.row_number;
  const page = source.page ?? source.source_page;
  if (/\.xls[xm]$/i.test(source.doc_name || '') && sheet && row > 0) {
    url.pathname = url.pathname.replace(/\/raw$/, '/viewer');
    url.searchParams.set('sheet', sheet);
    url.searchParams.set('locator', `${sheet}!R${row}`);
  }
  if (!url.hash && /\.pdf$/i.test(source.doc_name || '') && Number.isInteger(Number(page)) && page > 0) {
    url.hash = 'page=' + page;
  }
  const link = element('a', label);
  link.href = url.href;
  link.target = '_blank';
  link.rel = 'noopener noreferrer';
  return link;
}

function excerpt(text, query) {
  const block = element('blockquote', undefined, 'knowledge-excerpt');
  const match = query ? text.toLocaleLowerCase().indexOf(query.toLocaleLowerCase()) : -1;
  if (match < 0) {
    block.textContent = text;
  } else {
    block.append(text.slice(0, match), element('mark', text.slice(match, match + query.length)), text.slice(match + query.length));
  }
  return block;
}

export function passageCard(passage, query = '') {
  const source = passage.source || {};
  const row = element('li', undefined, 'knowledge-passage');
  const locator = address(source);
  if (locator) row.append(element('p', locator, 'lab-location'));
  row.append(excerpt(passage.text || 'Фрагмент без текста.', query));
  const link = originalLink(source);
  if (link) row.append(link);
  return row;
}

export function indexPreview({ docId, datasetId, sha, count }) {
  const details = element('details', undefined, 'index-preview');
  details.append(element('summary', 'Что в индексе'));
  const status = element('p', undefined, 'lab-location');
  status.setAttribute('role', 'status');
  const list = element('ul', undefined, 'knowledge-passages');
  const more = element('button', 'Ещё фрагменты', 'quiet');
  more.type = 'button';
  more.hidden = true;
  details.append(status, list, more);
  let requested = false;
  let revision;
  let offset;
  let shown = 0;
  let partialDrawing = false;

  async function load(reset = false) {
    if (reset) {
      list.replaceChildren();
      revision = offset = undefined;
      shown = 0;
      partialDrawing = false;
    }
    if (!docId || count === 0) {
      status.textContent = 'У файла пока нет сохранённых фрагментов.';
      return;
    }
    more.hidden = true;
    list.setAttribute('aria-busy', 'true');
    status.textContent = 'Читаем сохранённые фрагменты…';
    try {
      const { result } = await sourceTool('read_source', {
        doc_id: docId, dataset_id: datasetId, view: 'indexed', limit: 8, max_chars: 7200,
        ...(sha ? { source_sha256: sha } : {}),
        ...(revision ? { index_revision: revision, offset } : {}),
      });
      revision = result.index_revision;
      offset = result.next_offset;
      const passages = result.passages || [];
      partialDrawing ||= passages.some(passage =>
        passage.source?.model_locator?.coverage?.details?.records_omitted_by_index_limit > 0);
      list.append(...passages.map(passage => passageCard(passage)));
      shown += passages.length;
      const total = result.total_fragments ?? result.document_fragments ?? count ?? shown;
      const registered = result.document_fragments;
      status.textContent = total
        ? `Показано ${shown} из ${total} фрагментов для просмотра.` +
          (registered > total ? ` Всего записей по файлу в индексе: ${registered}.` : '') +
          (partialDrawing ? ' В поиске часть чертежа. Полное содержимое откройте в оригинале.' : '')
        : 'У файла пока нет сохранённых фрагментов.';
      more.textContent = 'Ещё фрагменты';
      more.onclick = () => void load();
      more.hidden = offset == null;
    } catch (failure) {
      const changed = ['INDEX_CHANGED_DURING_SEARCH', 'SOURCE_REVISION_CHANGED'].includes(failure.code);
      status.textContent = changed ? 'Индекс обновился. Откройте фрагменты сначала.' : failure.message;
      if (changed) list.replaceChildren();
      more.textContent = changed ? 'Показать сначала' : 'Повторить';
      more.onclick = () => void load(changed);
      more.hidden = failure.code === 'SOURCE_REVISION_CHANGED' && !!sha;
    } finally {
      list.removeAttribute('aria-busy');
    }
  }
  details.addEventListener('toggle', () => {
    if (details.open && !requested) {
      requested = true;
      void load();
    }
  });
  return details;
}
