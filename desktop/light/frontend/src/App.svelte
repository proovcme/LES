<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { errorMessage, request } from './lib/api';
  import type { Source } from './lib/contracts';
  import { sourceOrigin as pickSourceOrigin, sourceReadStart, sourcePage } from './lib/contracts';
  import { Workspace } from './lib/workspace.svelte';
  import { connectNativeClose } from './lib/native-close';
  import { rememberCompanion, syncCompanion } from './lib/engineering';
  import Icon from './components/Icon.svelte';
  import Modal from './components/Modal.svelte';
  import Answer from './components/Answer.svelte';
  import SourcePanel from './components/SourcePanel.svelte';
  import ScopePicker from './components/ScopePicker.svelte';
  import AgentMemory from './components/AgentMemory.svelte';
  import ModelSettings from './components/ModelSettings.svelte';
  import Mail from './components/Mail.svelte';
  import DataLibrary from './components/DataLibrary.svelte';
  import ProfileEditor from './components/ProfileEditor.svelte';
  import McpEditor from './components/McpEditor.svelte';
  import UpdatePanel from './components/UpdatePanel.svelte';
  import EngineeringModels from './components/EngineeringModels.svelte';

  let { workspace = new Workspace() }: { workspace?: Workspace } = $props();
  let modal = $state<'sessions' | 'scope' | 'attachment' | 'models' | 'mail' | 'data' | 'profiles' | 'mcp' | 'update' | 'engineering' | null>(null);
  let source = $state<Source | null>(null); let mobileNav = $state(false);
  let actionBusy = $state(false); let sessionQuery = $state('');
  let memoryOpen = $state(false); let memoryDirty = $state(false); let memoryEditor: AgentMemory;
  let composer: HTMLTextAreaElement; let transcript = $state<HTMLDivElement>(); let fileInput: HTMLInputElement;
  let indexFile = false;
  let sourceTrigger: HTMLElement | null = null; let followAnswer = $state(true);
  const disabled = $derived(workspace.busy || workspace.contextChanging || workspace.uploading || workspace.closing || actionBusy || workspace.loading);
  const scopeLabel = $derived(workspace.session?.scope.document_ids?.length ? `Выбрано документов: ${workspace.session.scope.document_ids.length}`
    : workspace.session?.scope.scope_type === 'mixed' ? 'Проект и наборы'
    : workspace.session?.scope.scope_type === 'folders' ? `Папки · ${workspace.session.scope.folder_roots?.length ?? 0}`
    : workspace.session?.scope.project_ids.length ? 'Документы проекта'
    : workspace.session?.scope.dataset_ids.length
    ? workspace.session.scope.dataset_ids.map((id) => workspace.datasets.find((item) => item.id === id)?.name || 'Набор недоступен').join(', ')
    : workspace.session?.scope.scope_type === 'all' ? 'Все документы' : 'Без набора документов');
  const sessions = $derived(workspace.sessions.filter((item) => item.title.toLocaleLowerCase('ru').includes(sessionQuery.toLocaleLowerCase('ru'))));
  const lastMessageText = $derived(workspace.messages.at(-1)?.text || '');
  const statusPath = $derived('/app/?view=status' + (workspace.session
    ? `&session=${encodeURIComponent(workspace.session.session_id)}` : ''));

  onMount(() => {
    workspace.beforeClose = async () => { await memoryEditor?.flush(); };
    const bridge = connectNativeClose(workspace);
    void bridge.ready.then(() => workspace.initialize()).then(() => {
      void syncCompanion().then(({ url }) => { if (url) rememberCompanion(url); }).catch(() => undefined);
      const url = new URL(location.href);
      const panel = url.searchParams.get('panel');
      if (panel === 'data' || panel === 'profiles' || panel === 'mcp' || panel === 'update' || panel === 'engineering'
        || (panel === 'models' && workspace.nativeModelSettings)) {
        modal = panel;
        url.searchParams.delete('panel');
        history.replaceState(history.state, '', url);
      }
      const localFile = url.searchParams.get('folder_file');
      const documentId = url.searchParams.get('document');
      const datasetId = url.searchParams.get('dataset');
      if (localFile || (documentId && datasetId)) {
        for (const k of ['folder_file', 'document', 'dataset']) url.searchParams.delete(k);
        history.replaceState(history.state, '', url);
        void action(async () => {
          if (!workspace.session) throw new Error('Сначала откройте диалог.');
          if (workspace.attachment) throw new Error('В черновике уже есть вложение. Сохраните его или уберите перед выбором другого источника.');
          if (localFile) {
            const selected = sessionStorage.getItem('les.folder.attachment');
            sessionStorage.removeItem('les.folder.attachment');
            if (selected !== localFile || !/^\d+$/.test(localFile)) throw new Error('Некорректный номер файла.');
            const base = '/folders/api/file/' + localFile;
            const detail = await request<{file:{name:string; ext:string}}>(base);
            if (['dwg', 'rvt', 'ifc'].includes(detail.file.ext)) {
              await workspace.attachFolderSource(localFile);
              return;
            }
            const response = await fetch(base + '/raw?attachment=true');
            if (response.status === 409) throw new Error('Папка или оригинал изменились. Обновите каталог и выберите файл снова.');
            if (response.status === 413) throw new Error('Файл больше 50 МБ. Для него доступен поиск цитат в папке.');
            if (!response.ok) throw new Error('Оригинал файла недоступен.');
            await workspace.attach(new File([await response.blob()], detail.file.name));
          } else if (documentId && datasetId) {
            await workspace.setScope({scope_type:'datasets', dataset_ids:[datasetId], project_ids:[], selected_sources_only:false, document_ids:[documentId]});
            workspace.notice = 'Выбран документ из результатов поиска.';
          }
        });
        return;
      }
      const forestFile = url.searchParams.get('forest_file') || '';
      const forestPath = url.searchParams.get('forest_path') || '';
      const forestHash = url.searchParams.get('forest_hash') || '';
      const forestName = url.searchParams.get('forest_name') || forestFile;
      const forestTopic = url.searchParams.get('forest_topic') || '';
      const forestFolder = url.searchParams.get('forest_folder') || '';
      const forestQuery = url.searchParams.get('forest_query') || '';
      if (forestFile || forestPath || forestHash || forestTopic || forestFolder || forestQuery) {
        for (const k of ['forest_file', 'forest_path', 'forest_hash', 'forest_name', 'forest_topic', 'forest_folder', 'forest_query']) {
          url.searchParams.delete(k);
        }
        history.replaceState(history.state, '', url);
        if (forestFile || forestPath || forestHash) {
          void bindForestDocument({ relPath: forestFile, fullPath: forestPath, hash: forestHash, name: forestName });
        } else {
          const parts: string[] = [];
          if (forestTopic) parts.push(`тема «${forestTopic}»`);
          if (forestFolder) parts.push(`папка «${forestFolder}»`);
          if (forestQuery) parts.push(`запрос «${forestQuery}»`);
          workspace.notice = `Контекст из Леса знаний: ${parts.join(' · ')}`;
          if (!workspace.text.trim()) {
            workspace.text = forestTopic
              ? `Собери ключевые факты по теме «${forestTopic}»`
              : forestQuery || `Что находится в папке «${forestFolder}»?`;
            workspace.changed();
          }
        }
      }
    }).catch(() => {
      workspace.loading = false;
      workspace.error = 'Не удалось включить сохранение при закрытии окна. Перезапустите Лес; запуск чата остановлен, чтобы сохранить ваши данные.';
    });
    return () => { bridge.dispose(); workspace.dispose(); };
  });
  $effect(() => {
    lastMessageText;
    if (followAnswer) void tick().then(() => { if (transcript) transcript.scrollTop = transcript.scrollHeight; });
  });
  async function action(callback: () => Promise<void>) {
    if (actionBusy) return;
    actionBusy = true;
    try { await memoryEditor?.flush(); await callback(); modal = null; mobileNav = false; await tick(); composer?.focus(); }
    catch (error) { workspace.error = errorMessage(error); }
    finally { actionBusy = false; }
  }
  async function navigate(path: string) {
    if (disabled) return;
    await action(async () => {
      await workspace.persist();
      const url = new URL(path, location.origin);
      location.assign(url);
    });
  }
  function openStatus() { return navigate(statusPath); }
  type LibraryDoc = { id: string; dataset_id: string; file_name: string; source_path?: string; file_hash?: string };
  async function bindForestDocument(target: { relPath: string; fullPath: string; hash: string; name: string }) {
    const norm = (value: string) => value.replace(/\\/g, '/').replace(/^\/+/, '');
    const wantRel = norm(target.relPath);
    const wantFull = norm(target.fullPath);
    const wantHash = (target.hash || '').trim().toLowerCase();
    const searchTerm = (target.name || target.relPath.split(/[\\/]/).pop() || '').trim();
    const byHashMatches: LibraryDoc[] = [];
    const byFullMatches: LibraryDoc[] = [];
    for (const ds of workspace.datasets) {
      try {
        const params = new URLSearchParams({ dataset_id: ds.id, q: searchTerm, offset: '0', limit: '50' });
        const page = await request<{ documents: LibraryDoc[] }>(`/api/light/library/file-identities?${params}`);
        for (const doc of page.documents || []) {
          const docSrc = norm(doc.source_path || '');
          const docHash = (doc.file_hash || '').trim().toLowerCase();
          if (wantFull && docSrc && docSrc === wantFull) {
            if (!wantHash || !docHash || docHash === wantHash) byFullMatches.push(doc);
          } else if (wantHash && docHash && docHash === wantHash) {
            if (!wantFull || !docSrc || docSrc === wantFull) byHashMatches.push(doc);
          }
        }
      } catch { /* Continue checking other datasets */ }
    }
    // Never bind a same-named file from another folder without exact path or hash verification.
    const exact = byFullMatches.length === 1
      ? byFullMatches[0]
      : (byFullMatches.length === 0 && byHashMatches.length === 1 ? byHashMatches[0] : null);
    const label = target.relPath || target.name;
    if (exact) {
      try {
        await workspace.setScope({
          scope_type: 'datasets',
          dataset_ids: [exact.dataset_id],
          project_ids: [],
          selected_sources_only: false,
          document_ids: [exact.id],
        });
        workspace.notice = `Закреплён документ из Леса знаний: ${exact.file_name}`;
      } catch (error) {
        workspace.notice = `Не удалось закрепить «${label}»: ${errorMessage(error)}`;
      }
    } else {
      workspace.notice = `Файл «${label}» не найден среди подключённых наборов LES RAG. Подключите его папку в «Данных», чтобы закрепить в поиске.`;
    }
    if (!workspace.text.trim() && label) {
      workspace.text = `Расскажи главное по файлу «${label}»`;
      workspace.changed();
    }
  }
  function openSource(value: Source) { sourceTrigger = document.activeElement as HTMLElement; source = value; }
  function openOrigin(value: import('./lib/contracts').SourceOrigin) {
    if (source) source = pickSourceOrigin(source, value);
  }
  async function closeSource() { source = null; await tick(); (sourceTrigger?.isConnected ? sourceTrigger : composer)?.focus(); }
  function keyboard(event: KeyboardEvent) {
    if (event.key === 'Enter' && !event.shiftKey && !event.isComposing && !event.ctrlKey && !event.altKey && !event.metaKey) {
      event.preventDefault(); followAnswer = true; void workspace.send();
    }
  }
  function chooseFile(index: boolean) {
    indexFile = index;
    modal = null;
    fileInput.click();
  }
  function openModels() {
    modal = 'models'; mobileNav = false;
  }
  function dropped(event: DragEvent) {
    event.preventDefault();
    const files = event.dataTransfer?.files;
    if (!files?.length) return;
    if (files.length > 1) { workspace.error = 'Прикрепляйте к вопросу по одному файлу. Для нескольких документов создайте набор.'; return; }
    void workspace.attach(files[0]);
  }
  function beforeLeave(event: BeforeUnloadEvent) {
    if (memoryDirty || workspace.busy || workspace.uploading || workspace.draftStatus.startsWith('Сохраняю') || workspace.draftStatus.startsWith('Черновик пока')) event.preventDefault();
  }
</script>

<svelte:window onbeforeunload={beforeLeave} />
<a class="skip-link" href="#chat-content">Перейти к диалогу</a>
<div class="app-shell">
  <nav class="app-nav" class:mobile-open={mobileNav} aria-label="Основная навигация">
    <a class="brand" href="/app/" aria-label="Лес — главный экран"><Icon name="tree" size={30} /><span>ЛЕС<small>RAG</small></span></a>
    <button class="new-chat" disabled={disabled} onclick={() => action(() => workspace.newSession())}><Icon name="plus" />Новый диалог</button>
    <div class="nav-links">
      <button class="nav-item selected" aria-current="page" onclick={() => { mobileNav = false; composer?.focus(); }}><Icon name="chat" />Чат</button>
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'sessions'; mobileNav = false; }}><Icon name="history" />Диалоги</button>
      <button class="nav-item" disabled={disabled} onclick={() => { memoryOpen = true; mobileNav = false; }}><Icon name="file" />Память</button>
      {#if workspace.nativeMail}
        <button class="nav-item" disabled={disabled} onclick={() => { modal = 'mail'; mobileNav = false; }}><Icon name="folder" />Почта</button>
      {/if}
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'data'; mobileNav = false; }}><Icon name="folder" />Данные</button>
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'engineering'; mobileNav = false; }}><Icon name="file" />Чертежи и модели</button>
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'profiles'; mobileNav = false; }}><Icon name="settings" />Профили чата</button>
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'mcp'; mobileNav = false; }}><Icon name="settings" />Подключения MCP</button>
      <button class="nav-item" disabled={disabled} onclick={() => navigate('/folders/')}><Icon name="tree" />Лес знаний</button>
    </div>
    <div class="nav-footer">
      <button class="nav-item" disabled={disabled} onclick={() => { modal = 'update'; mobileNav = false; }}><Icon name="status" />Обновление</button>
      <button class="nav-item" disabled={disabled} onclick={openStatus}><Icon name="status" />Состояние</button>
      {#if workspace.nativeModelSettings}
        <button class="nav-item" disabled={disabled} onclick={openModels}><Icon name="settings" />Модели</button>
      {/if}
      <p>В лесу нельзя заблудиться.</p>
    </div>
  </nav>
  <main>
    <header class="chat-header">
      <button class="mobile-menu icon-button quiet" aria-label={mobileNav ? 'Закрыть меню' : 'Открыть меню'} aria-expanded={mobileNav} onclick={() => mobileNav = !mobileNav}><Icon name={mobileNav ? 'close' : 'menu'} /></button>
      <div class="chat-heading"><h1>{workspace.session?.title || 'Новый диалог'}</h1></div>
      <div class="model-indicator" title="Назначенная модель ответов"><span>{workspace.model?.model_id || 'Модель не назначена'}<small>{workspace.service || 'Модель ответов'}{workspace.model?.status === 'blocked' ? ' · требует проверки' : ''}</small></span></div>
    </header>
    <div id="chat-content" class="chat-content" tabindex="-1">
      {#if workspace.notice}<p class="notice" role="status">{workspace.notice}</p>{/if}
      {#if workspace.loading}
        <div class="empty-state"><Icon name="tree" size={48} /><h2>Открываю ваши диалоги…</h2><p role="status">Загружаю историю и сохранённый черновик.</p></div>
      {:else}
        <div class="transcript" bind:this={transcript} onscroll={() => { if (transcript) followAnswer = transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight < 100; }}>
          <div class="conversation">
            {#if !workspace.messages.length}
              <div class="empty-state"><Icon name="chat" size={28} />
                {#if workspace.session && !workspace.model && (workspace.nativeModelSettings)}
                  <h2>Подключите модель</h2><p>Выберите локальную модель или API.<br />Затем добавьте документы и задайте вопрос.</p>
                  <button disabled={disabled} onclick={openModels}>Подключить модель</button>
                {:else}
                  <h2>Что найдём в ваших документах?</h2><p>Выберите набор или прикрепите файл.<br />Лес ответит и покажет источники.</p>
                  <button class="quiet" disabled={disabled || !workspace.session} onclick={() => modal = 'scope'}><Icon name="folder" />Выбрать документы</button>
                {/if}
              </div>
            {/if}
            {#each workspace.messages as message, index (`${workspace.session?.session_id}:${index}`)}
              <Answer {message} {openSource} sessionId={workspace.session?.session_id}
                excluded={workspace.isExcluded(message)} contextDisabled={disabled}
                toggleContext={workspace.exclusions ? () => workspace.toggleContext(message) : undefined}
                streaming={workspace.busy && index === workspace.messages.length - 1} />
            {/each}
          </div>
        </div>
        {#if !followAnswer && workspace.busy}<button class="latest quiet" onclick={() => { followAnswer = true; if (transcript) transcript.scrollTop = transcript.scrollHeight; }}>К ответу ↓</button>{/if}
      {/if}
      <div class="composer-zone">
        {#if workspace.error}<div class="error" role="alert"><p>{workspace.error}</p>{#if !workspace.session}<button class="quiet" disabled={workspace.loading} onclick={() => location.reload()}>Повторить подключение</button>{/if}</div>{/if}
        {#if workspace.busy || workspace.uploading || workspace.closing || workspace.status}<div class="activity" role="status" aria-live="polite">{#if workspace.closing}Сохраняю диалог перед закрытием…{:else if workspace.busy}<span class="activity-dot"></span>{workspace.status} · {workspace.elapsed} с{:else if workspace.uploading}<span class="activity-dot"></span>{workspace.indexingUpload ? 'Передаю файл в очередь…' : 'Читаю файл…'}{:else}{workspace.status}{/if}</div>{/if}
        {#if workspace.indexReceipt}
          <div class="attachment index-attachment">
            <Icon name="file" />
            <span role="status"><strong>{workspace.indexReceipt.name}</strong><small>{workspace.indexNotice}</small></span>
            {#if workspace.indexReady}<button type="button" class="quiet" disabled={disabled} onclick={() => action(() => workspace.useIndexedAttachments())}>Искать во вложениях</button>{/if}
            {#if !workspace.indexWatching}<button type="button" class="icon-button quiet" aria-label="Скрыть состояние индексации" onclick={() => workspace.dismissIndexNotice()}><Icon name="close" size={16} /></button>{/if}
          </div>
        {/if}
        <form class="composer" onsubmit={(event) => { event.preventDefault(); followAnswer = true; void workspace.send(); }}>

          {#if workspace.attachment}<div class="attachment"><Icon name="file" /><span>{workspace.attachment.name}</span><button type="button" class="icon-button quiet" aria-label="Убрать вложение" disabled={workspace.busy} onclick={() => { workspace.attachment = null; workspace.changed(); }}><Icon name="close" size={16} /></button></div>{/if}
          <label for="question" class="sr-only">Ваш вопрос Лесу</label>
          <textarea id="question" bind:this={composer} bind:value={workspace.text} oninput={() => workspace.changed()} onkeydown={keyboard} ondragover={(event) => event.preventDefault()} ondrop={dropped} placeholder="Спросите Лес…" rows="2" maxlength="20000" disabled={workspace.loading || workspace.closing || !workspace.session} aria-describedby="composer-hint"></textarea>
          <div class="composer-actions">
            <input class="sr-only" type="file" bind:this={fileInput} tabindex="-1" aria-label="Выбрать файл" onchange={() => { const file = fileInput.files?.[0]; if (file) void workspace.attach(file, indexFile); fileInput.value = ''; }} />
            <button type="button" class="icon-button quiet" aria-label={workspace.indexedAttachments ? 'Прикрепить файл' : 'Прикрепить файл для чтения'} aria-haspopup={workspace.indexedAttachments ? 'dialog' : undefined} disabled={disabled || !workspace.session} onclick={() => workspace.indexedAttachments ? modal = 'attachment' : chooseFile(false)}><Icon name="paperclip" /></button>
            <button type="button" class="scope-button quiet" aria-haspopup="dialog" disabled={disabled || !workspace.session} onclick={() => modal = 'scope'} title={scopeLabel}><Icon name="folder" /><span>{scopeLabel}</span></button>
            {#if workspace.busy}<button type="button" class="stop-button" aria-label="Остановить ответ" onclick={() => workspace.stop()}><Icon name="stop" /><span class="send-label">Остановить</span></button>{:else}<button type="submit" class="send-button" disabled={disabled || !workspace.session || !workspace.text.trim()} aria-label="Отправить вопрос"><Icon name="arrow" /><span class="send-label">Отправить</span></button>{/if}
          </div>
        </form>
        <div class="composer-footnote"><p class="draft-status" aria-live="polite">{workspace.draftStatus}</p><span id="composer-hint">Shift + Enter — новая строка</span></div>
      </div>
    </div>
  </main>
</div>

{#if modal === 'data'}
  <DataLibrary datasets={workspace.datasets} refresh={() => workspace.refreshDatasets()}
    useProject={(id) => workspace.setScope({ scope_type: 'project', project_ids: [id], dataset_ids: [], selected_sources_only: false })}
    showIndexing={openStatus} close={() => modal = null} />
{/if}
<AgentMemory bind:this={memoryEditor} bind:open={memoryOpen} projectId={workspace.session?.project_id || 0} onDirty={(value) => memoryDirty = value} />
{#if modal === 'sessions'}
  <Modal title="Ваши диалоги" close={() => modal = null}>
    <label for="session-search">Найти диалог</label><input id="session-search" type="search" bind:value={sessionQuery} placeholder="Название или начало вопроса" />
    <ul class="session-list">{#each sessions as session (session.session_id)}<li><button class="quiet session-button" disabled={actionBusy} aria-current={workspace.session?.session_id === session.session_id ? 'true' : undefined} onclick={() => action(() => workspace.openSession(session.session_id))}><span>{session.title || 'Новый диалог'}</span><small>{new Date(session.updated_at).toLocaleDateString('ru-RU')}</small></button></li>{:else}<li class="muted">Диалогов по этому запросу нет.</li>{/each}</ul>
    {#if workspace.error}<p class="error" role="alert">{workspace.error}</p>{/if}
  </Modal>
{:else if modal === 'scope' && workspace.session}
  <ScopePicker scope={workspace.session.scope} datasets={workspace.datasets} save={(scope) => workspace.setScope(scope)} close={() => modal = null} />
{:else if modal === 'models'}
  <ModelSettings close={() => { modal = null; void workspace.refreshModel().catch((error) => { workspace.error = errorMessage(error); }); }} />
{:else if modal === 'mail'}
  <Mail close={() => { modal = null; }} />
{:else if modal === 'profiles'}
  <ProfileEditor session={workspace.session ?? undefined} close={() => modal = null} />
{:else if modal === 'mcp'}
  <McpEditor close={() => modal = null} />
{:else if modal === 'update'}
  <UpdatePanel close={() => modal = null} />
{:else if modal === 'engineering'}
  <EngineeringModels refresh={() => workspace.refreshDatasets()} close={() => modal = null}
    currentProject={workspace.session?.scope.project_ids[0]}
    useProject={(id) => action(() => workspace.setScope({ scope_type: 'project', project_ids: [id], dataset_ids: [], selected_sources_only: false }))} />
{:else if modal === 'attachment'}
  <Modal title="Прикрепить файл" close={() => modal = null}>
    <p>Прочитать файл в этом диалоге или сохранить его в наборе «Вложения чата» для поиска.</p>
    {#if workspace.indexWatching}<p class="muted">Сначала дождитесь окончания текущей индексации.</p>{/if}
    <div class="modal-footer">
      <button type="button" class="quiet" onclick={() => chooseFile(false)}>Прочитать в чате</button>
      <button type="button" disabled={workspace.indexWatching} onclick={() => chooseFile(true)}>Добавить в поиск</button>
    </div>
  </Modal>
{/if}
{#if source}{#key `${source.index}:${source.doc_id}:${source.source_sha256}:${source.view_sha256}:${sourceReadStart(source)}:${sourcePage(source)}`}
  {@const selected = source}
  <SourcePanel source={selected} close={() => { if (source === selected) void closeSource(); }} selectOrigin={openOrigin} />
{/key}{/if}
{#if workspace.draftConflict}
  <Modal title="Два черновика одного диалога" close={() => workspace.draftConflict = null}>
    <p>В другом окне сохранён другой текст. Выберите, какую версию оставить.</p>
    <label for="local-draft">В этом окне</label><textarea id="local-draft" value={workspace.text} readonly rows="4"></textarea>
    <label for="remote-draft">Сохранённая версия</label><textarea id="remote-draft" value={workspace.draftConflict.text} readonly rows="4"></textarea>
    <div class="modal-footer"><button class="quiet" onclick={() => action(() => workspace.resolveDraft(false))}>Загрузить сохранённую</button><button onclick={() => action(() => workspace.resolveDraft(true))}>Оставить мою</button></div>
  </Modal>
{/if}
