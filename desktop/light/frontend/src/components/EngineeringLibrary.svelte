<script lang="ts">
  import { onMount } from 'svelte';
  import { errorMessage, request } from '../lib/api';
  import { engineering } from '../lib/engineering';
  import Icon from './Icon.svelte';

  let { url, project, viewer }: { url: string; project: string; viewer: string } = $props();
  type Node = { id: string; kind: 'dataset' | 'document'; label: string; dataset_id?: string; document_id?: string };
  let nodes = $state<Node[]>([]);
  let loading = $state(true);
  let loadError = $state('');
  let selected = $state('');
  let query = $state('');
  let limit = $state(25);
  let pending = $state('');
  let opened = $state<{ id: string; url?: string; error?: string }>();
  const datasets = $derived(nodes.filter(node => node.kind === 'dataset'));
  const files = $derived(nodes.filter(node => node.kind === 'document' && node.document_id
    && /\.(dwg|dxf|rvt|ifc|nwd|nwc)$/i.test(node.label)
    && (!selected || node.dataset_id === selected)
    && node.label.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase())));
  const names = $derived(new Map(datasets.map(node => [node.id.replace(/^ds:/, ''), node.label])));
  const requests = new Map<string, string>();

  async function load() {
    loading = true; loadError = '';
    try { nodes = (await request<{ nodes: Node[] }>('/api/light/forest')).nodes; }
    catch (failure) { loadError = errorMessage(failure); }
    finally { loading = false; }
  }
  onMount(() => { void load(); });

  function original(file: Node) {
    return '/api/documents/by-id/' + encodeURIComponent(file.document_id || '') + '/raw?'
      + new URLSearchParams({ dataset_id: file.dataset_id || '', doc_name: file.label });
  }
  async function prepare(file: Node) {
    if (!file.document_id || pending) return;
    pending = file.id;
    opened = undefined;
    const request_id = requests.get(file.id) || crypto.randomUUID();
    requests.set(file.id, request_id);
    try {
      const result = await engineering<{ url: string }>(url, 'preview_library', {
        doc_id: file.document_id, dataset_id: file.dataset_id, project_id: project, request_id,
      });
      opened = { id: file.id, url: result.url };
    } catch (failure) {
      opened = { id: file.id, error: errorMessage(failure) };
    } finally { pending = ''; }
  }
</script>

<div class="library-filters">
  <label for="engineering-dataset">Набор Леса
    <select id="engineering-dataset" bind:value={selected} onchange={() => { limit = 25; }}>
      <option value="">Все наборы</option>
      {#each datasets as item (item.id)}<option value={item.id.replace(/^ds:/, '')}>{item.label}</option>{/each}
    </select>
  </label>
  <label for="engineering-name">Имя файла
    <input id="engineering-name" type="search" bind:value={query} oninput={() => { limit = 25; }} />
  </label>
</div>
{#if loadError}
  <p class="error" role="alert">{loadError}</p>
  <button class="quiet" onclick={load}>Обновить список</button>
{:else if loading}
  <p role="status">Открываем каталог Леса…</p>
{:else if !files.length}
  <p class="muted">Подходящих чертежей и моделей нет.</p>
{:else}
  <ul class="library-models">
    {#each files.slice(0, limit) as file (file.id)}
      <li>
        <div>
          <strong>{file.label.split(/[\\/]/).at(-1)}</strong>
          <p class="muted">{names.get(file.dataset_id || '')}</p>
          <p class="muted path">{file.label}</p>
        </div>
        {#if opened?.id === file.id && opened.url}
          <a class="button" href={opened.url} target="_blank" rel="noopener noreferrer">Открыть в Увязке<Icon name="external" /></a>
        {:else}
          <button class="quiet" disabled={!!pending} onclick={() => prepare(file)}>
            {pending === file.id ? 'Проверяем файл…' : 'Подготовить просмотр'}
          </button>
        {/if}
        {#if opened?.id === file.id && opened.error}
          <div class="handoff">
            <p class="error" role="alert">{opened.error}</p>
            <div class="source-actions">
              <a class="button quiet" href={viewer} target="_blank" rel="noopener noreferrer">Выбрать в просмотрщике</a>
              <a class="button quiet" href={original(file)} target="_blank" rel="noopener noreferrer">Открыть оригинал</a>
            </div>
          </div>
        {/if}
      </li>
    {/each}
  </ul>
  {#if files.length > limit}<button class="quiet" onclick={() => { limit += 25; }}>Ещё файлы</button>{/if}
{/if}

<style>
  .library-filters { display:grid; grid-template-columns:repeat(2, minmax(0, 1fr)); gap:12px; margin:12px 0; }
  .library-models { list-style:none; padding:0; margin:0 0 12px; }
  .library-models li { display:grid; grid-template-columns:minmax(0, 1fr) auto; align-items:center; gap:8px 16px; padding:12px 0; border-top:1px solid var(--forest-line); }
  .library-models strong, .library-models p { overflow-wrap:anywhere; }
  .library-models p { margin:3px 0 0; }
  .path { font-size:.85rem; }
  .handoff { grid-column:1 / -1; }
  @media (max-width:560px) { .library-filters, .library-models li { grid-template-columns:1fr; } }
</style>
