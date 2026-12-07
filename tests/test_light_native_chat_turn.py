"""Native request -> model/tools -> durable history, with no application Python server."""
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread, Event
from types import SimpleNamespace
import hashlib
import json
import os
import sqlite3
import subprocess
import sys

import httpx
import pytest
from proxy.services.model_connection_registry_service import ModelConnectionRegistry
from proxy.services.model_connection_contracts import (ConnectionLocality,ConnectionRole,CapabilityName,CapabilityObservation,CapabilitySnapshot,CapabilityState)
from tests.test_light_native_api import free_port, wait_for, MODEL_BRIDGE_TOKEN
from tests.pdf_fixtures import pdfium_library, write_pdf

PATH='/api/light/internal-chat'
HEADERS={'X-Les-Model-Token':MODEL_BRIDGE_TOKEN}

@pytest.fixture
def native_turn(tmp_path, request):
    program=os.getenv('LES_TEST_NATIVE_API')
    if not program:pytest.skip('Build native API and set LES_TEST_NATIVE_API')
    mode = getattr(request, 'param', None)
    component = os.getenv('LES_TEST_OPTIONAL_SKILL_ARCHIVE')
    if mode == 'optional-skill' and not component:
        pytest.skip('Provide the optional Python archive and colocated API descriptor')
    small = mode == 'rag-small'
    rag = mode in ('rag','rag-small')
    qdrant = os.getenv('LES_TEST_NATIVE_QDRANT')
    if rag and not qdrant:
        pytest.skip('Provide the native Qdrant binary for the RAG turn')
    state=tmp_path/'Состояние 日本語';state.mkdir();database=state/'meta.db'
    seen=[];wire_receipts=[];scripts=[];blocked=Event();release=Event()
    class Model(BaseHTTPRequestHandler):
        def log_message(self,*args):pass
        def do_POST(self):
            wire=self.rfile.read(int(self.headers['Content-Length']))
            wire_receipts.append((len(wire), hashlib.sha256(wire).hexdigest()))
            body=json.loads(wire)
            seen.append(body);script=scripts.pop(0) if scripts else {'text':'Ответ 日本語'}
            if callable(script):script=script(body)
            self.send_response(200);self.send_header('Content-Type','text/event-stream');self.end_headers()
            def send(delta,finish=None):
                self.wfile.write(('data: '+json.dumps({'model':'fixture:9b','choices':[{'delta':delta,'finish_reason':finish}]},ensure_ascii=False)+'\n\n').encode());self.wfile.flush()
            try:
                if script.get('tool') or script.get('calls'):
                    calls=script.get('calls') or [script]
                    send({'tool_calls':[{'index':i,'id':f'call-fixture-{i}','type':'function','function':{'name':item['tool'],'arguments':json.dumps(item.get('args',{}),ensure_ascii=False)}} for i,item in enumerate(calls)]},'tool_calls')
                else:send({'content':script.get('text','Ответ 日本語')},None if script.get('broken') or script.get('wait') else script.get('finish','stop'))
                if script.get('wait'):
                    blocked.set();release.wait(timeout=15)
                    if script.get('complete_after_wait'):send({},'stop');self.wfile.write(b'data: [DONE]\n\n');self.wfile.flush()
                if not script.get('broken') and not script.get('wait'):self.wfile.write(b'data: [DONE]\n\n');self.wfile.flush()
            except OSError:pass
    model=ThreadingHTTPServer(('127.0.0.1',0),Model);thread=Thread(target=model.serve_forever,daemon=True);thread.start()
    registry=ModelConnectionRegistry(database)
    context_tokens=8192 if small else 24000
    revision=registry.create_connection(display_name='Fixture',base_url=f'http://127.0.0.1:{model.server_port}/v1',model_id='fixture:9b',locality=ConnectionLocality.LOOPBACK,requested_context_tokens=context_tokens,secret_ref=None,extension_type=None,actor='admin:test')
    registry.bind_role(ConnectionRole.ANSWER,revision.revision_id,expected_binding_revision=None,actor='admin:test')
    observed=datetime(2026,1,1,tzinfo=timezone.utc)
    registry.save_capability_snapshot(CapabilitySnapshot('cap:chat-turn',revision.revision_id,tuple(CapabilityObservation(cap,CapabilityState.SUPPORTED,'probe',observed) for cap in (CapabilityName.CHAT_COMPLETIONS,CapabilityName.STREAMING,CapabilityName.TOOLS)),observed,datetime(2099,1,1,tzinfo=timezone.utc),{'observed_context_tokens':str(context_tokens)}),actor='admin:test')
    (state/'.env').write_text('TRUSTED_NETWORKS=127.0.0.1/32\nTRUSTED_NETWORK_ROLE=admin\n',encoding='utf-8')
    port=free_port();children=[];log=(state/'api.log').open('wb')
    env={**os.environ,'LES_INTERNAL_MODEL_TOKEN':MODEL_BRIDGE_TOKEN,'LES_ENV_PATH':str(state/'.env'),'LES_STARTUP_BACKGROUND_MUTATIONS':'false',
         'LES_NATIVE_PDFIUM':str(pdfium_library()),
         'PYTHONHOME':str(tmp_path/'no-python'),'PYTHONPATH':str(tmp_path/'no-application'),'PATH':str(tmp_path/'no-programs')}
    for key in ('LES_LIGHT_QDRANT_URL','LES_LIGHT_QDRANT_API_KEY','LES_INTERNAL_INGEST_TOKEN','LES_NATIVE_EMBEDDING_SPEC'):env.pop(key,None)
    if os.getenv('LES_TEST_SKILL_PYTHON'):env['LES_SKILL_PYTHON']=os.environ['LES_TEST_SKILL_PYTHON']
    if mode == 'optional-skill':
        import zipfile
        env.pop('LES_SKILL_PYTHON', None)
        archive_path = Path(component)
        with archive_path.open('rb') as archive_bytes:
            archive_key = hashlib.file_digest(archive_bytes, 'sha256').hexdigest()
        installed = state / 'components/skill-python' / archive_key
        with zipfile.ZipFile(archive_path) as archive:
            archive.extractall(installed)
    client=httpx.Client(base_url=f'http://127.0.0.1:{port}',timeout=20,trust_env=False)
    storage = embeddings = None
    def start(frontend=None):
        args = [program, '--listen', f'127.0.0.1:{port}', '--state', str(state), '--database', str(database)]
        if frontend:
            args.extend(['--frontend-assets', str(frontend)])
        p=subprocess.Popen(args,env=env,cwd=tmp_path,stdout=log,stderr=log,creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0));children.append(p)
        wait_for(lambda:client.get('/api/profiles').status_code==200, timeout=30);return p
    try:
        if rag:
            from backend.light_qdrant_runtime import LightQdrantRuntime
            from tests.native_batch_fixtures import NativeBatchEmbeddings
            from tests.test_light_native_intake_execution import settings
            storage = LightQdrantRuntime(Path(qdrant), state)
            storage.start()
            embeddings = NativeBatchEmbeddings(database)
            with (state/'.env').open('a', encoding='utf-8') as file:
                file.write('\n'.join(f"{key}='{value}'" for key, value in settings().items()))
            env.update(LES_LIGHT_QDRANT_URL=storage.url, LES_LIGHT_QDRANT_API_KEY=storage.api_key,
                       LES_INTERNAL_INGEST_TOKEN='d'*64, LES_STARTUP_BACKGROUND_MUTATIONS='true')
        start()
        yield SimpleNamespace(client=client,database=database,state=state,seen=seen,wire_receipts=wire_receipts,scripts=scripts,children=children,start=start,registry=registry,revision=revision,blocked=blocked,release=release,env=env,embeddings=embeddings)
    finally:
        release.set();client.close()
        for child in children:
            if child.poll() is None:child.kill()
            child.wait(timeout=10)
        if storage: storage.stop()
        if embeddings: embeddings.close()
        log.close();model.shutdown();model.server_close();thread.join(timeout=5)


@pytest.mark.skipif(os.name == 'nt', reason='Uses a synthetic executable reader with a POSIX shebang')
@pytest.mark.parametrize('native_turn', ['public'], indirect=True)
def test_folder_rvt_attaches_by_reference_and_checks_edition(native_turn, tmp_path):
    turn = native_turn
    readers = tmp_path / 'reader-kit'
    readers.mkdir()
    reader = readers / 'ifccs-rvt-metadata'
    reader.write_text(f'#!{sys.executable} -E\n' + """
import json
import sys
from pathlib import Path

original, request, output = map(Path, sys.argv[2:])
options = json.loads(request.read_text())
signature = '1' * 64
if options['mode'] == 'inventory':
    output.write_text(json.dumps({'schema_version': 2, 'schema_sha256': signature,
        'classes': [{'name': 'Level'}, {'name': 'ProjectInfo'}]}))
else:
    with original.open('rb') as file:
        name = file.readline().decode().strip()
    incomplete = name.startswith('ЧАСТИЧНЫЙ')
    if incomplete and options['offset'] != 0:
        sys.exit(3)
    row = {'class_name': 'Level', 'identity': {'element_id': 10}, 'root_fields': {'m_name': name}}
    info = {'class_name': 'ProjectInfo', 'identity': {'element_id': 20},
            'root_fields': {'m_projectAddress': '12 Test Road'}}
    data = ''.join(json.dumps(item) + '\\n' for item in (row, info)).encode()
    output.write_bytes(data)
    output.with_suffix('.summary.json').write_text(json.dumps({
        'schema_version': 2, 'schema_sha256': signature, 'output_bytes': len(data),
        'record_count': 2, 'status': 'extracted_requires_review',
        'pagination': {'offset': options['offset'], 'returned': 2, 'next_offset': 2 if incomplete else None},
    }))
""".lstrip(), encoding='utf-8')
    reader.chmod(0o755)
    (readers / 'reader-receipt.json').write_text(json.dumps({
        'schema': 'les.engineering-reader-assets.v1',
        'files': {reader.name: hashlib.sha256(reader.read_bytes()).hexdigest()},
    }), encoding='utf-8')
    turn.children[-1].terminate()
    turn.children[-1].wait(timeout=10)
    turn.env.update(LES_ENGINEERING_READERS=str(readers), LES_FOLDERS_ONLY='1', LES_STATE_ROOT=str(turn.state))
    chrome = os.getenv('LES_TEST_FOLDER_CHROME')
    frontend = Path(__file__).resolve().parents[1] / 'desktop/light/frontend/dist'
    turn.start(frontend if chrome else None)

    root = tmp_path / 'originals'
    root.mkdir()
    original = root / 'Fixture.rvt'
    with original.open('wb') as file:
        file.write('Уровень КОНТРОЛЬ 73\n'.encode())
        file.truncate(51 * 1024 * 1024)
    client = turn.client
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path': str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=20)
    hit = client.get(base + '/search', params={'q':'КОНТРОЛЬ'}).raise_for_status().json()['hits'][0]
    project = client.get(base + f'/file/{hit["id"]}').raise_for_status().json()['project_data']
    assert project['fields'][0]['kind'] == 'project_address'
    assert project['fields'][0]['value'] == '12 Test Road'
    assert project['fields'][0]['source']['native_id'] == '20'
    raw = client.get(base + f'/file/{hit["id"]}/raw?attachment=true')
    assert raw.status_code == 413
    receipt = client.post(base + f'/chat-source/{hit["id"]}').raise_for_status().json()
    assert receipt['name'] == original.name
    store = turn.state / 'storage/chat_attachments'
    card = json.loads((store / f'{receipt["attachment_id"]}.json').read_text())
    assert (store / card['stored_name']).stat().st_size < 4096

    if chrome:
        from forest.tests.browser_journey import with_browser

        def journey(command, evaluate, click):
            command('Page.navigate', url=str(client.base_url.join('/folders/')))
            wait_for(lambda: evaluate("document.querySelector('#table-body tr[data-id]')?.textContent.includes('Fixture.rvt')"))
            evaluate("document.querySelector('#table-body tr[data-id]').click()")
            wait_for(lambda: evaluate("document.querySelector('#insp-name')?.textContent === 'Fixture.rvt'"))
            click('insp-ask-chat')
            wait_for(lambda: evaluate("document.querySelector('.attachment')?.textContent.includes('Fixture.rvt')"))
            assert evaluate("location.pathname === '/app/'")

        with_browser(chrome, tmp_path, journey)

    question = {'question': 'Что указано про уровень КОНТРОЛЬ?', 'attachment_id': receipt['attachment_id']}
    client.post('/api/chat', json=question).raise_for_status()
    assert 'Уровень КОНТРОЛЬ 73' in json.dumps(turn.seen[-1]['messages'], ensure_ascii=False)
    assert str(root) not in json.dumps(turn.seen[-1]['messages'], ensure_ascii=False)
    sent = len(turn.seen)
    with original.open('r+b') as file:
        file.write('Уровень КОНТРОЛЬ 74\n'.encode())
    rejected = client.post('/api/chat', json=question)
    assert rejected.status_code == 409 and rejected.json()['code'] == 'FOLDER_SOURCE_CHANGED', rejected.text
    assert len(turn.seen) == sent

    (root / 'Partial.rvt').write_text('ЧАСТИЧНЫЙ уровень\n', encoding='utf-8')
    client.post(base + '/reindex').raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=20)
    partial, = client.get(base + '/search', params={'q':'ЧАСТИЧНЫЙ'}).raise_for_status().json()['hits']
    saved = client.get(base + f'/file/{partial["id"]}').raise_for_status().json()
    assert saved['file']['text_status'] == 'indexed'
    assert saved['engineering_coverage']['reader_stop'] == 'reader_error'
    assert saved['engineering_coverage']['records_read'] == 2
    assert saved['project_data']['fields'][0]['value'] == '12 Test Road'

def test_json_and_stream_share_native_turn_and_repeated_key_never_calls_model(native_turn):
    t=native_turn;request={'question':'Привет 日本語','session_id':'fixture-turn'};headers={**HEADERS,'Idempotency-Key':'once'}
    assert t.client.post(PATH,json=request).status_code==404
    response=t.client.post(PATH,json=request,headers=headers).raise_for_status()
    assert response.headers['x-les-handler']=='rust.chat'
    result=response.json();assert result['answer']=='Ответ 日本語';assert len(t.seen)==1
    metrics=result['retrieval_trace']['contexts'][-1]['stream_metrics']
    assert metrics['content_bytes']==len(result['answer'].encode('utf-8'))
    assert metrics['wire_bytes_received']>metrics['content_bytes'] and metrics['limit'] is None
    assert request['question'] not in json.dumps(result['retrieval_trace'],ensure_ascii=False)
    assert t.client.post(PATH,json=request,headers=headers).raise_for_status().json()==result
    assert len(t.seen)==1
    assert t.client.post(PATH,json={**request,'question':'Другой'},headers=headers).status_code==409
    stream=t.client.post(PATH+'/stream',json={**request,'question':'Поток'},headers=HEADERS).raise_for_status().text
    assert 'event: token' in stream and 'event: final' in stream and 'event: error' not in stream
    with sqlite3.connect(t.database) as db:
        rows=db.execute('SELECT answer,crag_status,success FROM chat_history ORDER BY id').fetchall()
    assert rows==[('Ответ 日本語','UNVALIDATED',1)]*2

@pytest.mark.parametrize('native_turn', ['public'], indirect=True)
def test_public_chat_reports_exact_stream_limit_and_keeps_it_in_history(native_turn):
    t = native_turn
    limit = 1024 * 1024
    for route in ('/api/chat', '/api/chat/stream'):
        t.scripts.append({'text': 'x' * (limit + 1)})
        session = 'diagnostics-' + route.rsplit('/', 1)[1]
        response = t.client.post(route, json={'question': 'Диагностика лимита', 'session_id': session})
        if route.endswith('/stream'):
            frames = response.raise_for_status().text.split('\n\n')
            error = next(json.loads(line[6:]) for frame in frames if 'event: error' in frame
                         for line in frame.splitlines() if line.startswith('data: '))
        else:
            assert response.status_code == 503
            error = response.json()
        assert error['code'] == 'UPSTREAM_RESPONSE_TOO_LARGE'
        assert error['model_call'] == 1
        metrics = error['stream_metrics']
        assert metrics['protocol'] == 'openai_sse'
        assert metrics['limit'] == {'name': 'response_payload_bytes', 'observed': limit + 1, 'maximum': limit}
        assert metrics['content_bytes'] == limit + 1 and metrics['separate_reasoning_bytes'] == 0
        history = t.client.get('/api/chat/history', params={'session_id': session}).raise_for_status().json()
        meta = history[-1]['meta']
        assert history[-1]['history_id'] == error['history_id']
        assert meta['artifact']['error']['stream_metrics'] == metrics
        prepared = meta['retrieval_trace']['last_model_request']
        assert prepared['model_call'] == 1 and isinstance(prepared['omissions'], list)
        assert any(row['kind'] == 'request' and row['tokens'] > 0 for row in prepared['sections'])
        events = [json.loads(line) for line in (t.state/'api.log').read_text(encoding='utf-8').splitlines()
                  if line.startswith('{')]
        correlated = [row for row in events if row.get('history_id') == error['history_id']]
        request, = [row for row in correlated if row['event'] == 'chat_provider_request']
        assert request['model_call'] == 1
        assert t.seen[-1]['max_tokens'] == request['sent_output_limit'] == prepared['available_output_tokens']
        assert (request['request_bytes'], request['request_sha256']) == t.wire_receipts[-1]
        assert not any('Диагностика лимита' in str(row) or 'x' * 100 in str(row) for row in correlated)


def test_broken_provider_preserves_exact_cause_and_partial_text_without_final(native_turn):
    t=native_turn;t.scripts.append({'text':'Полученная часть 日本語','broken':True})
    stream=t.client.post(PATH+'/stream',json={'question':'Обрыв','session_id':'broken'},headers=HEADERS).raise_for_status().text
    assert 'event: error' in stream and 'UPSTREAM_STREAM_INTERRUPTED' in stream and 'event: final' not in stream
    with sqlite3.connect(t.database) as db:
        answer,status,success,artifact=db.execute('SELECT answer,crag_status,success,artifact_json FROM chat_history').fetchone()
    assert answer=='Полученная часть 日本語' and status=='FAILED' and success==0
    assert json.loads(artifact)['error']['code']=='UPSTREAM_STREAM_INTERRUPTED'

def test_command_palette_and_both_turn_routes_work_without_model_generation(native_turn):
    t=native_turn
    palette=t.client.get('/api/commands').raise_for_status()
    assert palette.headers['x-les-handler']=='rust.chat-commands'
    assert [row['cmd'] for row in palette.json()['commands']]==['/сводка','/мсп','/проекты','/команды']
    request={'question':'/HELP','session_id':'command-fixture'}
    answer=t.client.post(PATH,json=request,headers=HEADERS).raise_for_status().json()
    assert answer['command']['action']=='help' and answer['crag_status']=='DETERMINISTIC'
    stream=t.client.post(PATH+'/stream',json={'question':'/mcp'},headers=HEADERS).raise_for_status().text
    assert 'event: final' in stream and 'mcp_info' in stream and not t.seen
    with sqlite3.connect(t.database) as db:
        assert db.execute('SELECT crag_status,success FROM chat_history ORDER BY id').fetchall()==[('DETERMINISTIC',1)]*2

def test_truncated_generation_is_saved_but_never_marked_as_a_completed_answer(native_turn):
    t=native_turn;t.scripts.append({'text':'Незавершённая часть','finish':'length'})
    stream=t.client.post(PATH+'/stream',json={'question':'Длинный ответ'},headers=HEADERS).raise_for_status().text
    assert 'MODEL_OUTPUT_LIMIT_REACHED' in stream and 'event: final' not in stream
    with sqlite3.connect(t.database) as db:
        assert db.execute('SELECT answer,crag_status,success FROM chat_history').fetchone()==('Незавершённая часть','FAILED',0)

def source_pdf(t, pages=None):
    path=write_pdf(t.state/'Оригинал 日本語.pdf',pages or ['FIRST PAGE ONLY','Physical second page '+('ABCDE12345 '*120)+'END'])
    digest=hashlib.sha256(path.read_bytes()).hexdigest()
    with sqlite3.connect(t.database) as db:
        db.execute("CREATE TABLE datasets(id TEXT PRIMARY KEY,name TEXT,status TEXT,chunk_count INTEGER,dataset_scope TEXT,module_id TEXT)")
        db.execute("INSERT INTO datasets VALUES ('ds','Fixture','INDEXED',2,'user','')")
        db.execute('CREATE TABLE documents(id TEXT,dataset_id TEXT,file_name TEXT,source_path TEXT,file_hash TEXT)')
        db.execute('INSERT INTO documents VALUES (?,?,?,?,?)',('registered-document','ds','folder/Source.pdf',str(path),digest))
    return path,digest


def test_literal_miss_reads_the_same_pinned_pdf_page_without_claiming_a_match(native_turn):
    t=native_turn;path,digest=source_pdf(t)
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2,'q':'NOT PRESENT IN THIS PDF','max_chars':24}},
                      {'text':'Фраза не найдена. Страница прочитана [Источник 1]'}])
    result=t.client.post(PATH,json={'question':'Проверь фразу на второй странице','dataset_ids':['ds']},headers=HEADERS).raise_for_status().json()
    tools=result['artifact']['tool_results'];first=tools[0]['result']
    assert first['literal_lookup']=={'matched':False,'code':'PDF_QUERY_NOT_FOUND'}
    assert first.get('selection')!='literal_match'
    assert ''.join(p['result']['text'] for p in tools)=='Physical second page '+('ABCDE12345 '*120)+'END'
    assert all(p['result']['page']==2 and p['result']['source_sha256']==digest for p in tools)
    assert 'Дословное совпадение не найдено' in tools[0]['warnings'][0]
    assert hashlib.sha256(path.read_bytes()).hexdigest()==digest

def test_native_tool_reads_real_page_and_finishes_all_cursors_before_model_answer(native_turn):
    t=native_turn;path,digest=source_pdf(t);before=path.read_bytes()
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2,'max_chars':24}}, {'text':'Страница прочитана [Источник 1]'}])
    response=t.client.post(PATH,json={'question':'Прочти вторую страницу целиком','dataset_ids':['ds']},headers=HEADERS).raise_for_status().json()
    assert len(t.seen)==2 and 'FIRST PAGE ONLY' not in json.dumps(t.seen,ensure_ascii=False)
    payloads=response['artifact']['tool_results'];assert len(payloads)==2
    assert ''.join(p['result']['text'] for p in payloads)=='Physical second page '+('ABCDE12345 '*120)+'END'
    assert payloads[1]['result']['offset']==24
    assert all(p['result']['doc_id']=='registered-document' and p['result']['source_sha256']==digest for p in payloads)
    assert all(s['page']==2 and s['doc_id']=='registered-document' and '#page=2' in s['url'] for s in response['source_map'])
    assert path.read_bytes()==before and response['success'] is True
    original=t.client.get(response['source_map'][0]['url']).raise_for_status()
    assert original.headers['x-les-handler']=='rust.documents' and original.content==before
    stale=t.client.get('/api/documents/by-id/registered-document/raw',params={'source_sha256':'0'*64})
    assert stale.status_code==409 and stale.json()['code']=='SOURCE_REVISION_CHANGED'

def test_pdf_failure_never_requests_confident_final_and_survives_history_reload(native_turn):
    t=native_turn;_,digest=source_pdf(t)
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':999,'source_sha256':digest}}, {'text':'SHOULD NEVER BE REQUESTED'}])
    response=t.client.post(PATH,json={'question':'Прочти страницу','dataset_ids':['ds'],'session_id':'pdf-error'},headers=HEADERS)
    assert response.status_code==503 and response.json()['code']=='PDF_PAGE_OUT_OF_RANGE'
    assert len(t.seen)==1
    history=t.client.get('/api/chat/history',params={'session_id':'pdf-error'}).raise_for_status().json()
    assert 'PDF_PAGE_OUT_OF_RANGE' in json.dumps(history) and 'SHOULD NEVER' not in json.dumps(history)

def test_hard_process_stop_recovers_partial_text_without_replaying_model(native_turn):
    t=native_turn;t.scripts.append({'text':'До падения 日本語','wait':True})
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=1) as pool:
        future=pool.submit(t.client.post,PATH+'/stream',json={'question':'Ожидание','session_id':'crash'},headers={**HEADERS,'Idempotency-Key':'crashed'})
        assert t.blocked.wait(timeout=5)
        def checkpointed():
            with sqlite3.connect(t.database) as db:return db.execute("SELECT answer FROM chat_history WHERE session_id='crash'").fetchone()==('До падения 日本語',)
        wait_for(checkpointed)
        t.children[-1].kill();t.children[-1].wait(timeout=5);t.release.set()
        try:future.result(timeout=10)
        except httpx.HTTPError:pass
    t.start()
    replay=t.client.post(PATH,json={'question':'Ожидание','session_id':'crash'},headers={**HEADERS,'Idempotency-Key':'crashed'})
    assert replay.status_code==409 and replay.json()['code']=='CHAT_REQUEST_NOT_REPLAYABLE'
    assert len(t.seen)==1
    with sqlite3.connect(t.database) as db:
        answer,status,artifact=db.execute("SELECT answer,crag_status,artifact_json FROM chat_history WHERE session_id='crash'").fetchone()
    assert (answer,status)==('До падения 日本語','INTERRUPTED') and 'CHAT_INTERRUPTED' in artifact
    history = t.client.get('/api/chat/history', params={'session_id': 'crash'}).raise_for_status().json()
    assert history[-1]['text'] == answer
    assert history[-1]['crag'] == 'INTERRUPTED'
    assert history[-1]['meta']['partial'] is True

def test_agent_write_uses_native_revisions_and_retry_never_repeats_the_effect(native_turn):
    t=native_turn
    sid=t.client.post('/api/workspace/sessions',json={'title':'Agent fixture'}).raise_for_status().json()['session_id']
    t.scripts.extend([
        {'tool':'agent_workspace','args':{'operation':'read','area':'files','path':'Результат 日本語.txt'}},
        {'tool':'agent_workspace','args':{'operation':'save','area':'files','path':'Результат 日本語.txt','expected_revision':'missing','text':'Создано Rust 日本語'}},
        {'text':'Файл сохранён.'},
    ])
    request={'question':'Сохрани рабочий файл','session_id':sid,'mode':'agent'};headers={**HEADERS,'Idempotency-Key':'write-once'}
    response=t.client.post(PATH,json=request,headers=headers).raise_for_status().json()
    assert len(t.seen)==3
    results=response['artifact']['tool_results'];assert results[-1]['result']['changed'] is True
    files=list(t.state.rglob('Результат 日本語.txt'));assert len(files)==1 and files[0].read_text(encoding='utf-8')=='Создано Rust 日本語'
    revision=results[-1]['result']['revision']
    assert t.client.post(PATH,json=request,headers=headers).raise_for_status().json()==response
    assert len(t.seen)==3 and revision==results[-1]['result']['revision']

@pytest.mark.parametrize('native_turn', [None, 'optional-skill'], indirect=True)
def test_external_python_skill_runs_autonomously_through_the_native_turn(native_turn):
    if not os.getenv('LES_TEST_SKILL_PYTHON') and not (native_turn.state / 'components/skill-python').exists():
        pytest.skip('Set LES_TEST_SKILL_PYTHON to the isolated skill runtime')
    t=native_turn;library=t.state/'storage/skills';package=library/'external-fixture';package.mkdir(parents=True)
    (package/'SKILL.md').write_text('External compatibility fixture',encoding='utf-8')
    script=package/'calculate.py';script.write_text('import importlib.util\ndef calculate(value):\n    assert importlib.util.find_spec("backend") is None\n    assert importlib.util.find_spec("proxy") is None\n    return {"value":value["n"]*2}\n',encoding='utf-8')
    (library/'approved-compute.json').write_text(json.dumps([{'skill':'external-fixture','path':'calculate.py','entrypoint':'calculate','sha256':hashlib.sha256(script.read_bytes()).hexdigest()}]),encoding='utf-8')
    t.scripts.extend([{'tool':'run_skill_calculation','args':{'skill':'external-fixture','path':'calculate.py','items':[{'id':'one','input':{'n':21}}]}},{'text':'Вычисление завершено.'}])
    result=t.client.post(PATH,json={'question':'Выполни одобренный внешний навык','mode':'agent'},headers=HEADERS).raise_for_status().json()
    tool=result['artifact']['tool_results'][0]
    assert tool['status']=='ok' and tool['result']['succeeded']==1
    assert tool['result']['rows'][0]['result']=={'value':42} and len(t.seen)==2

def test_unapproved_external_skill_does_not_provision_python(native_turn):
    turn = native_turn
    library = turn.state / 'storage/skills'
    (library / 'unapproved').mkdir(parents=True)
    (library / 'unapproved/calculate.py').write_text('def calculate(value): return value', encoding='utf-8')
    turn.scripts.extend([
        {'tool': 'run_skill_calculation', 'args': {
            'skill': 'unapproved', 'path': 'calculate.py', 'items': [{'id': 'first', 'input': {}}]
        }},
        {'text': 'Скрипт требует разрешения.'},
    ])
    result = turn.client.post(PATH, json={'question': 'Выполни скрипт', 'mode': 'agent'}, headers=HEADERS).raise_for_status().json()
    tool = result['artifact']['tool_results'][0]
    assert tool['status'] == 'error' and tool['result']['code'] == 'SKILL_NOT_APPROVED'
    assert not (turn.state / 'components/skill-python').exists()
    assert not (turn.state / 'artifacts/skill-compute').exists()


def test_original_link_supports_unindexed_files_and_exact_legacy_provenance(native_turn):
    t=native_turn;path,digest=source_pdf(t)
    with sqlite3.connect(t.database) as db:db.execute('UPDATE documents SET file_hash=NULL')
    original=t.client.get('/api/documents/by-id/registered-document/raw').raise_for_status()
    assert original.content==path.read_bytes() and original.headers['x-les-handler']=='rust.documents'
    linked=t.client.get('/api/documents/by-id/old-chunk-id/raw',params={'dataset_id':'ds','doc_name':'folder/Source.pdf','source_sha256':digest}).raise_for_status()
    assert linked.content==path.read_bytes()
    assert t.client.get('/api/documents/by-id/old-chunk-id/raw').status_code==404
    part=t.client.get('/api/documents/by-id/registered-document/raw',headers={'Range':'bytes=5-14'}).raise_for_status()
    assert part.status_code==206 and part.content==path.read_bytes()[5:15]
    assert part.headers['content-range']==f'bytes 5-14/{path.stat().st_size}'
    assert t.client.head('/api/documents/by-id/registered-document/raw').raise_for_status().content==b''

@pytest.mark.parametrize('native_turn', ['public'], indirect=True)
def test_native_open_rejects_cross_origin_and_stale_citations_before_launch(native_turn):
    source_pdf(native_turn)
    endpoint = '/api/documents/by-id/registered-document/open-native'
    foreign = native_turn.client.post(endpoint, headers={'Sec-Fetch-Site': 'cross-site'})
    assert foreign.status_code == 403 and foreign.json()['code'] == 'SOURCE_OPEN_ORIGIN_DENIED'
    stale = native_turn.client.post(endpoint, headers={'Sec-Fetch-Site': 'same-origin'},
                                    params={'source_sha256': '0' * 64})
    assert stale.status_code == 409 and stale.json()['code'] == 'SOURCE_REVISION_CHANGED'


def test_explicit_selected_file_binds_its_short_name_but_never_another_file(native_turn):
    t=native_turn;source_pdf(t)
    t.scripts.extend([{'tool':'read_pdf_source','args':{'dataset_id':'ds','doc_name':'Source.pdf','page':2}},{'text':'Прочитано [Источник 1]'}])
    request={'question':'Прочти вторую страницу выбранного файла','dataset_ids':['ds'],'target_file':'folder/Source.pdf','selected_sources_only':True}
    result=t.client.post(PATH,json=request,headers=HEADERS).raise_for_status().json()
    assert result['artifact']['tool_results'][0]['result']['doc_name']=='folder/Source.pdf'
    t.scripts.append({'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2}})
    blocked=t.client.post(PATH,json={**request,'target_file':'different.pdf'},headers=HEADERS)
    assert blocked.status_code==503 and blocked.json()['code']=='TOOL_SCOPE_VIOLATION'
    assert len(t.seen)==3


def test_rejected_extension_call_exposes_schema_and_can_repair_before_physical_read(native_turn):
    t=native_turn;_,digest=source_pdf(t)
    t.client.post(PATH,json={'question':'Prepare','dataset_ids':['ds']},headers=HEADERS).raise_for_status()
    access=next(tool['function']['name'] for tool in t.seen[-1]['tools'] if tool['function']['name'].startswith('use_extensions_'))
    arguments={'doc_id':'registered-document','page':2,'source_sha256':digest}
    t.scripts.extend([
        {'tool':access,'args':{'operation':'call','tool_name':'read_pdf_source','arguments':arguments}},
        {'tool':access,'args':{'operation':'call','name':'read_pdf_source','arguments':arguments}},
        {'text':'Прочитана страница [Источник 1]'},
    ])
    result=t.client.post(PATH,json={'question':'Read actual page','dataset_ids':['ds']},headers=HEADERS).raise_for_status().json()
    rejected,read=result['artifact']['tool_results']
    assert rejected['status']=='error' and rejected['result']['code']=='TOOL_SCHEMA_INVALID'
    assert rejected['result']['input_schema']['properties']['name']['type']=='string'
    assert 'input_schema' in json.dumps(t.seen[-2],ensure_ascii=False)
    assert read['status']=='ok' and read['result']['tool']=='read_pdf_source'
    assert read['result']['result']['complete'] is True
    assert result['source_map'][0]['page']==2


def test_grounded_pdf_chat_keeps_bound_workspace_reachable_and_rereads_after_save(native_turn):
    t=native_turn;path,digest=source_pdf(t)
    sid=t.client.post('/api/workspace/sessions',json={'title':'Sources and workspace'}).raise_for_status().json()['session_id']
    request={'question':'Сохрани результат в рабочие файлы','dataset_ids':['ds'],'session_id':sid,'mode':'agent'}
    t.client.post(PATH,json={**request,'question':'Prepare'},headers=HEADERS).raise_for_status()
    schemas=t.seen[-1]['tools'];names=[tool['function']['name'] for tool in schemas]
    assert 'read_pdf_source' in names and 'search_sources' in names
    access=next(name for name in names if name.startswith('use_extensions_'))
    read={'operation':'read','area':'files','path':'Result.txt'}
    t.scripts.extend([
        {'tool':access,'args':{'operation':'call','name':'agent_workspace','arguments':read}},
        {'tool':access,'args':{'operation':'call','name':'agent_workspace','arguments':{
            'operation':'save','area':'files','path':'Result.txt','expected_revision':'missing','text':'NATIVE WORKSPACE CONTENT'}}},
        {'tool':access,'args':{'operation':'call','name':'agent_workspace','arguments':read}},
        {'text':'Результат записан и прочитан.'},
    ])
    result=t.client.post(PATH,json=request,headers=HEADERS).raise_for_status().json()
    rows=result['artifact']['tool_results']
    assert len(rows)==3 and all(row['status']=='ok' for row in rows)
    assert 'NATIVE WORKSPACE CONTENT' in json.dumps(rows[-1])
    assert list(t.state.rglob('Result.txt'))[0].read_text(encoding='utf-8')=='NATIVE WORKSPACE CONTENT'
    assert hashlib.sha256(path.read_bytes()).hexdigest()==digest


def test_failed_native_workspace_write_has_an_incomplete_execution_receipt(native_turn):
    t=native_turn
    sid=t.client.post('/api/workspace/sessions',json={'title':'Write failure'}).raise_for_status().json()['session_id']
    t.scripts.extend([{'tool':'agent_workspace','args':{'operation':'save','area':'files','path':'failed.txt','expected_revision':'wrong','text':'not saved'}},
                     {'text':'Файл сохранён.'}])
    result=t.client.post(PATH,json={'question':'Сохрани файл','session_id':sid,'mode':'agent'},headers=HEADERS).raise_for_status().json()
    receipt=result['artifact']['execution_receipt']
    assert receipt['status']=='incomplete' and receipt['kind']=='agent_file'
    assert result['artifact']['completion_status']=='incomplete' and 'не выполнена' in result['answer']
    assert result['execution']['status']=='incomplete' and result['completion_status']=='incomplete'
    history=t.client.get('/api/chat/history',params={'session_id':sid}).raise_for_status().json()
    assert history[-1]['meta']['completion_status']=='incomplete' and history[-1]['meta']['execution']==result['execution']
    assert not list(t.state.rglob('failed.txt'))


def test_physical_pdf_changed_during_generation_never_commits_a_confident_final(native_turn):
    t=native_turn;path,digest=source_pdf(t)
    def changed(body):
        stat=path.stat();raw=path.read_bytes();path.write_bytes(b'X'+raw[1:])
        os.utime(path,ns=(stat.st_atime_ns,stat.st_mtime_ns))
        return {'text':'Уверенный ответ [Источник 1]'}
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2}},changed])
    stream=t.client.post(PATH+'/stream',json={'question':'Прочти страницу','dataset_ids':['ds'],'session_id':'pdf-changed'},headers=HEADERS).raise_for_status().text
    assert 'SOURCE_REVISION_CHANGED' in stream and 'event: final' not in stream
    with sqlite3.connect(t.database) as db:
        status,success,artifact=db.execute('SELECT crag_status,success,artifact_json FROM chat_history').fetchone()
    assert status=='FAILED' and success==0
    assert json.loads(artifact)['tool_results'][0]['result']['source_sha256']==digest


def test_unindexed_physical_pdf_citation_uses_the_hash_of_the_read_handle(native_turn):
    t=native_turn;_,digest=source_pdf(t)
    with sqlite3.connect(t.database) as db:db.execute("UPDATE documents SET file_hash='' WHERE id='registered-document'")
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2,'source_sha256':digest}},
                     {'text':'Прочитана страница [Источник 1]'}])
    result=t.client.post(PATH,json={'question':'Прочти страницу','dataset_ids':['ds']},headers=HEADERS).raise_for_status().json()
    source=result['source_map'][0]
    assert source['source_sha256']==digest and 'source_sha256='+digest in source['url']
    assert hashlib.sha256(t.client.get(source['url']).raise_for_status().content).hexdigest()==digest


@pytest.mark.skipif(os.name!='nt',reason='Windows process identity for OCR scratch cleanup')
def test_restart_removes_only_old_ocr_bitmaps_with_a_dead_owner(native_turn,tmp_path):
    import sys,time
    t=native_turn;scratch=t.state/'storage/ocr-tmp';scratch.mkdir(parents=True,exist_ok=True)
    producer=subprocess.Popen([sys.executable,'-c','pass']);producer.wait(timeout=10)
    dead=scratch/f'page-{producer.pid}-17.bmp';dead.write_bytes(b'owned temporary bitmap')
    active=scratch/f'page-{os.getpid()}-18.bmp';active.write_bytes(b'live owner')
    recent=scratch/f'page-{producer.pid}-19.bmp';recent.write_bytes(b'recent file')
    other=scratch/'keep.bmp';other.write_bytes(b'not an OCR filename')
    for path in [dead,active,other]:os.utime(path,(time.time()-120,time.time()-120))
    t.children[-1].terminate();t.children[-1].wait(timeout=10);t.start()
    assert not dead.exists()
    assert active.read_bytes()==b'live owner' and recent.read_bytes()==b'recent file' and other.read_bytes()==b'not an OCR filename'


def test_unindexed_pdf_without_a_revision_stops_before_a_model_followup(native_turn):
    t=native_turn;source_pdf(t)
    with sqlite3.connect(t.database) as db:db.execute("UPDATE documents SET file_hash='' WHERE id='registered-document'")
    t.scripts.extend([{'tool':'read_pdf_source','args':{'doc_id':'registered-document','page':2}},
                     {'text':'This must not be generated.'}])
    stream=t.client.post(PATH+'/stream',json={'question':'Прочти страницу','dataset_ids':['ds']},headers=HEADERS).raise_for_status().text
    assert 'PDF_REVISION_REQUIRED' in stream and 'event: final' not in stream
    assert len(t.seen)==1
