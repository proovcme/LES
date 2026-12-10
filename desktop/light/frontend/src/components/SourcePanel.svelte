<script lang="ts">
  import { onMount } from 'svelte';
  import { ApiError, errorMessage, request } from '../lib/api';
  import type { Source, SourceOrigin } from '../lib/contracts';
  import { sourcePage, sourcePlace, sourceDigest, sourceReadStart } from '../lib/contracts';
  import Modal from './Modal.svelte';
  import Icon from './Icon.svelte';
  import SourceReader from './SourceReader.svelte';
  import SourceFigures from './SourceFigures.svelte';
  import EngineeringSource from './EngineeringSource.svelte';
  let { source, close, selectOrigin }: { source: Source; close: () => void;
    selectOrigin?: (value: SourceOrigin) => void } = $props();
  let loading = $state(true); let error = $state(''); let documentError = $state('');
  let doc = $state<{ id: string; file_name: string } | null>(null);
  let preview = $state(false); let preparing = $state(false);
  let reading = $state(false);
  let figures = $state(false);
  let page = $state(1); let imageURL = $state('');
  let imageLoading = $state(false);
  let alive = true;
  const digest = $derived(sourceDigest(source));
  const folderSource = $derived(source.evidence_kind === 'folder_original');
  const folderHref = $derived.by(() => {
    const id = /^folder:(\d+)$/.exec(source.doc_id || '')?.[1];
    if (!folderSource || !id || !digest || !/^[a-f0-9]{64}$/i.test(digest)) return '';
    const base = `/folders/api/file/${id}/raw?sha256=${digest}`;
    if (Number.isSafeInteger(source.archive_member) && (source.archive_member ?? -1) >= 0) {
      return `${base}&member=${source.archive_member}`;
    }
    if (source.page) return `${base}#page=${sourcePage(source)}`;
    return `${base}&attachment=true`;
  });
  const identity = $derived(new URLSearchParams({
    dataset_id: source.dataset_id || '', doc_name: source.doc_name || '',
    source_sha256: digest || '',
  }));
  const base = $derived(doc ? `/api/documents/by-id/${encodeURIComponent(doc.id)}` : '');
  const pdf = $derived(/\.pdf$/i.test(doc?.file_name || ''));
  const snapshot = $derived(source.model_locator?.provider === 'uvyazka');
  const workbook = $derived(/\.(xlsx|xlsm|xls)$/i.test(doc?.file_name || '') ? {
    sheet: source.locator?.sheet ?? source.sheet_name,
    row: source.locator?.row ?? source.row,
  } : undefined);
  onMount(() => {
    page = sourcePage(source);
    if (folderSource) {
      loading = false;
      return;
    }
    void request<{ document: { id: string; file_name: string } }>(`/api/documents/by-id/${encodeURIComponent(source.doc_id || 'source')}?${identity}`)
      .then((value) => { if (alive) doc = value.document; })
      .catch((failure) => { if (alive) error = errorMessage(failure); })
      .finally(() => { if (alive) loading = false; });
    return () => { alive = false; if (imageURL) URL.revokeObjectURL(imageURL); };
  });
  async function showOriginal() {
    if (!doc || preparing) return;
    if (!pdf) {
      reading = true;
      return;
    }
    preparing = true; documentError = '';
    try {
      const result = await fetch(`${base}/pdf-contour/pages/${page}/preview?${identity}`, { signal: AbortSignal.timeout(30000) });
      if (!result.ok) {
        const body = await result.json().catch(() => ({}));
        throw new ApiError(typeof body.detail === 'string' ? body.detail : 'Не удалось открыть страницу.');
      }
      const blob = await result.blob();
      if (!alive) return;
      if (imageURL) URL.revokeObjectURL(imageURL);
      imageURL = URL.createObjectURL(blob); imageLoading = true;
      preview = true;
    } catch (failure) { documentError = errorMessage(failure); }
    finally { preparing = false; }
  }
  async function openNative() {
    documentError = '';
    try { await request(`${base}/open-native?${identity}`, { method: 'POST' }); }
    catch (failure) { documentError = errorMessage(failure); }
  }
</script>
<Modal title={source.model_locator?.source_name || source.doc_name || 'Доказательство'} {close} wide>
  <p class="eyebrow">Источник {source.index}{sourcePlace(source)}</p>
  {#if source.locator?.section_heading || source.section_heading}<p>{source.locator?.section_heading || source.section_heading}</p>{/if}
  {#if source.quote || source.snippet}<blockquote class="evidence">{source.quote || source.snippet}</blockquote>{:else}<p class="muted">У этого источника не сохранена цитата. Проверьте оригинал.</p>{/if}
  {#if selectOrigin && source.equivalent_sources?.length}
    <details>
      <summary>Тот же текст в других оригиналах ({source.equivalent_sources.length})</summary>
      <p class="muted">У каждого оригинала своя редакция и место в документе.</p>
      <div class="source-actions">
        {#each source.equivalent_sources as origin}
          <button class="quiet" title={origin.doc_name} onclick={() => selectOrigin?.(origin)}>
            <Icon name="file" />{origin.doc_name?.split(/[\\/]/).pop() || 'Документ'}{sourcePlace({ ...origin, index: source.index })}
          </button>
        {/each}
      </div>
    </details>
  {/if}
  {#if loading}<p role="status">Проверяю оригинал…</p>{/if}
  {#if error}<p class="error" role="alert">{error}</p>{/if}
  {#if folderHref}
    <div class="source-actions">
      <a class="button quiet" href={folderHref} target="_blank" rel="noopener"><Icon name="external" />Открыть оригинал</a>
    </div>
  {/if}
  {#if source.model_locator?.provider === 'uvyazka'}
    <EngineeringSource target={source.model_locator} />
  {:else if source.model_locator?.provider === 'les'}
    <p>{source.model_locator.identifiers?.handle ? 'Handle DWG' : 'ElementId Revit'} <strong>{source.model_locator.native_id}</strong></p>
    {#each source.model_locator.coverage.limitations ?? [] as limitation}
      <p class="muted">{limitation}</p>
    {/each}
  {/if}
  {#if doc}
    {#if !digest}<p class="muted">Для этой цитаты редакция файла не сохранена. Доступен текущий оригинал.</p>{/if}
    <div class="source-actions">
      {#if pdf}<button class="quiet" onclick={() => reading = !reading}>{reading ? 'Скрыть текст' : 'Прочитать текст'}</button>{/if}
      {#if /\.docx$/i.test(doc.file_name)}<button class="quiet" onclick={() => figures = !figures}>{figures ? 'Скрыть рисунки' : 'Рисунки и вложения'}</button>{/if}
      {#if source.model_locator?.provider !== 'les'}
        <button onclick={showOriginal} disabled={preparing}><Icon name="file" />{preparing ? 'Открываю…' : snapshot ? 'Показать снимок данных' : 'Показать оригинал'}</button>
      {/if}
      <a class="button quiet" href={`${base}/raw?${identity}`} download={doc.file_name}><Icon name="external" />{snapshot ? 'Скачать снимок' : 'Скачать'}</a>
      <button class="quiet" onclick={openNative}>{snapshot ? 'Открыть файл снимка' : 'Открыть в приложении'}</button>
    </div>
    {#if reading}
      {#key `${doc.id}:${page}`}
        <SourceReader docId={doc.id} datasetId={source.dataset_id} {digest}
          initialOffset={sourceReadStart(source)}
          viewSHA={source.view_sha256}
          {page} {pdf} {workbook} />
      {/key}
    {/if}
    {#if figures}<SourceFigures docId={doc.id} {digest} />{/if}
    {#if preview && pdf}
      <form class="page-selector" onsubmit={(event) => { event.preventDefault(); void showOriginal(); }}>
        <label for="source-page">Страница</label><input id="source-page" type="number" min="1" step="1" bind:value={page} required /><button class="quiet" disabled={preparing}>Перейти</button>
      </form>
    {/if}
    {#if documentError}<p class="error" role="alert">{documentError}</p>{/if}
    {#if imageURL && preview}
      {#if imageLoading}<p role="status">Показываю страницу…</p>{/if}
      <img class="pdf-page" src={imageURL} alt={`Страница ${page}: ${doc.file_name}`} onload={() => imageLoading = false} onerror={() => { imageLoading = false; documentError = 'Не удалось отобразить страницу.'; }} />
    {/if}
  {/if}
  <div class="modal-footer"><button class="quiet" onclick={close}><Icon name="back" />Вернуться к ответу</button></div>
</Modal>
