"""Run paired Forest/Qdrant retrieval on a frozen synthetic corpus."""
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
import json
import os
import re
import shutil
import sqlite3
import statistics
import subprocess
import time
import httpx
import pytest
from proxy.services.model_connection_contracts import (
    CapabilityName, CapabilityObservation, CapabilitySnapshot,
    CapabilityState, ConnectionLocality, ConnectionRole,
)
from tests.test_light_native_api import free_port, gateway, wait_for
from tests.test_light_native_chat_turn import native_turn

CORPUS = {
    'pumps.txt': 'Протокол настройки насосной. Подача воды идёт через насос Н-17. Уставка давления 410 кПа. При остановке рабочего агрегата автоматически включается резервный насос.',
    'fire.txt': 'Журнал системы пожаротушения. Испытана спринклерная сеть. Запас воды 36 м³. Датчик СП-24 расположен над входом в аппаратную.',
    'vent.txt': 'Паспорт приточной установки ПВ-42. Производительность 2850 м³/ч. На подаче установлен фильтр грубой очистки класса G4.',
    'commission.txt': 'Программа пусконаладки вентиляции. Критерий сдачи приточной установки — отклонение расхода до 8 процентов. Измеряют расход после замены фильтра.',
    'power.txt': 'Ведомость питания шкафа ШУ-93. Допустимая мощность 18 кВт. Для бесперебойной работы цепей автоматики предусмотрен ИБП с батареями.',
    'doors.txt': 'Наладка системы контроля доступа. При пропадании электропитания замок Д-14 разблокируется. Отдельная линия сигнализации уходит на пост охраны.',
    'roof.txt': 'Руководство по кровле. Теплоизоляция из минеральной ваты 180 мм. Стыки пароизоляции проклеивают, чтобы ограничить перенос влаги.',
    'lighting.txt': 'Протокол освещённости. На контрольном участке Л-8 измерено 370 лк. Светильники у запасного выхода входят в аварийную группу.',
}
QUERIES = [
    ('exact', 'ПВ-42', {'vent.txt': '2850 м³/ч'}),
    ('exact', 'СП-24', {'fire.txt': '36 м³'}),
    ('exact', 'ШУ-93', {'power.txt': '18 кВт'}),
    ('paraphrase', 'Что подхватывает перекачку жидкости при отказе основного механизма?', {'pumps.txt': 'резервный насос'}),
    ('paraphrase', 'Сохранится ли подача тока на управление при отключении сети?', {'power.txt': 'ИБП с батареями'}),
    ('paraphrase', 'Можно ли выйти, если обесточился электронный замок?', {'doors.txt': 'разблокируется'}),
    ('two_docs', 'Какой расход у приточной установки и с какой погрешностью его принимают?', {'vent.txt': '2850 м³/ч', 'commission.txt': '8 процентов'}),
    ('missing', 'Какое сопротивление заземления трансформатора Т-415?', {}),
]

@contextmanager
def embedding_service(native_turn, tmp_path):
    t = native_turn
    executable = shutil.which('ollama')
    if not executable:
        pytest.skip('Use an existing Ollama executable and a cached qwen3-embedding:0.6b model')
    port = free_port()
    base = f'http://127.0.0.1:{port}'
    log = (tmp_path/'ollama.log').open('wb')
    ollama = subprocess.Popen([executable, 'serve'], stdout=log, stderr=log,
                              env={**os.environ,'OLLAMA_HOST':f'127.0.0.1:{port}','OLLAMA_NUM_PARALLEL':'1','OLLAMA_MAX_LOADED_MODELS':'1'})
    try:
        wait_for(lambda: httpx.get(base+'/api/tags',timeout=1).status_code==200, timeout=15)
        model = 'qwen3-embedding:0.6b'
        tags = httpx.get(base+'/api/tags',timeout=2).json()['models']
        assert any(tag['name']==model for tag in tags)
        sample = httpx.post(base+'/v1/embeddings',json={'model':model,'input':['проверка']},timeout=30).raise_for_status().json()
        dimension = len(sample['data'][0]['embedding'])
        revision = t.registry.create_connection(display_name='Isolated benchmark',base_url=base+'/v1', model_id=model,
            locality=ConnectionLocality.LOOPBACK, requested_context_tokens=4096,secret_ref=None,extension_type=None,actor='admin:test')
        observed=datetime(2026,1,1,tzinfo=timezone.utc)
        t.registry.save_capability_snapshot(CapabilitySnapshot('cap:local-benchmark',revision.revision_id,
            (CapabilityObservation(CapabilityName.EMBEDDINGS,CapabilityState.SUPPORTED,'probe',observed),), observed,
            datetime(2099,1,1,tzinfo=timezone.utc),{'observed_context_tokens':'4096'}),actor='admin:test')
        current=t.registry.get_role_binding(ConnectionRole.EMBEDDINGS)
        t.registry.bind_role(ConnectionRole.EMBEDDINGS,revision.revision_id,expected_binding_revision=current.binding_revision,actor='admin:test')
        settings=t.state/'.env'
        raw=settings.read_text()
        settings.write_text(raw.replace("EMBEDDING_MODEL='fixture'",f"EMBEDDING_MODEL='{model}'").replace("RAG_VECTOR_SIZE='2'",f"RAG_VECTOR_SIZE='{dimension}'"))
        yield model
    finally:
        ollama.terminate()
        ollama.wait(timeout=15)
        log.close()


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_small_corpus(native_turn, tmp_path):
    t = native_turn
    with embedding_service(t, tmp_path):
        root=tmp_path/'corpus'
        root.mkdir()
        for name,value in CORPUS.items():
            (root/name).write_text(value,encoding='utf-8')
        local='/folders/api'
        t.client.post(local+'/switch-root',json={'path':str(root)}).raise_for_status()
        wait_for(lambda: t.client.get(local+'/status').json().get('phase')=='ready', timeout=20)
        dataset=t.client.post('/api/rag/datasets',json={'name':'Isolated retrieval smoke'}).raise_for_status().json()['id']
        job=t.client.post('/api/rag/index-external',json={'path':str(root),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
        def finished():
            item=t.client.get('/api/light/intake',params={'id':job}).raise_for_status().json()
            assert item.get('status')!='failed', item
            return item if item.get('status')=='completed' else None
        info=wait_for(finished,timeout=55)
        assert info.get('indexed')==len(CORPUS),info
        rows=[]
        for kind,question,need in QUERIES:
            local_res=t.client.get(local+'/search',params={'q':question,'limit':3}).raise_for_status().json()['hits']
            response=t.client.post('/api/rag/sources/call',json={'tool':'search_sources','args':{
                'q':question,'dataset_ids':[dataset],'view':'passages','limit':12}}).raise_for_status().json()
            passages=response['result']['passages']
            local_names=[item['name'] for item in local_res]
            indexed_names=list(dict.fromkeys(Path(item['source']['doc_name']).name for item in passages))[:3]
            row={'kind':kind,'q':question,'expected':list(need),'local_top3':local_names,'indexed_top3':indexed_names}
            if need:
                t.scripts.append({'text':'Контроль доставки: ответ синтетического сервиса.'})
                t.client.post('/api/chat',json={'question':question,'mode':'search','retrieval_mode':'indexed',
                    'scope':{'scope_type':'datasets','dataset_ids':[dataset]}}).raise_for_status()
                wire=json.dumps(t.seen[-1]['messages'],ensure_ascii=False)
                row['facts_at_model']=[name for name,fact in need.items() if fact in wire]
            rows.append(row)
        print('SMOKE_RESULT',json.dumps(rows,ensure_ascii=False))


CORPUS_REVISION = '3df3eeaac92935482e51a7c97a8de317863bab7d'
SUITE_DIR = Path(__file__).with_name('forest-search-scale-984')


def normalized(text):
    text = re.sub(r'<\/?mark>', '', text, flags=re.IGNORECASE)
    text = text.replace('`', '').replace('**', '')
    return ' '.join(text.casefold().split())


def frozen_docs(root):
    paths = subprocess.check_output(
        ['git', 'ls-tree', '-r', '--name-only', CORPUS_REVISION, 'docs/modules', 'docs/acceptance'],
        text=True,
    ).splitlines()
    # Omit the report from the previous smoke run and keep Markdown from the
    # two documentation trees. Training data and native fixtures stay outside.
    paths = [path for path in paths if path.endswith('.md') and not path.endswith('forest-source-984.md')]
    docs = {}
    for path in paths:
        relative = path.removeprefix('docs/')
        body = subprocess.check_output(['git', 'show', f'{CORPUS_REVISION}:{path}'])
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(body)
        docs[relative] = body.decode('utf-8')
    return docs


def cases_for(docs):
    docs_plain = {name:normalized(body) for name, body in docs.items()}
    cases = []
    facts = []
    for line in (SUITE_DIR / 'facts.tsv').read_text(encoding='utf-8').splitlines():
        name, exact, paraphrase, evidence = line.split('\t')
        assert normalized(evidence) in docs_plain[name], (name, evidence)
        facts.append((name, paraphrase, evidence))
        cases.extend([('exact', exact, {name:evidence}), ('paraphrase', paraphrase, {name:evidence})])

    # Distinct headings from existing documents, in stable source order.
    # This measures navigation and does not inflate factual coverage.
    headings = []
    for name, body in docs.items():
        for heading in re.findall(r'(?m)^#{2,3} (.{21,135})$', body):
            key = normalized(heading)
            if sum(key in doc for doc in docs_plain.values()) == 1:
                headings.append(('heading', heading, {name:heading}))
                break
        if len(headings) == 64:
            break
    assert len(headings) == 64
    cases.extend(headings)

    # Each source is kept at most twice in the composed questions.
    for index in range(20):
        first, second = facts[index], facts[(index + 11) % len(facts)]
        assert first[0] != second[0]
        question = f'{first[1]} {second[1]}'
        cases.append(('two_docs', question, {first[0]:first[2], second[0]:second[2]}))

    absent = (SUITE_DIR / 'absent.txt').read_text(encoding='utf-8').splitlines()
    for question in absent:
        identifier = re.search(r'[А-Я]+-\d{5}', question)[0]
        assert all(identifier.casefold() not in body for body in docs_plain.values()), identifier
        cases.append(('absent', question, {}))
    return cases


def duration(call, *args, **kwargs):
    started = time.monotonic()
    value = call(*args, **kwargs)
    return value, round((time.monotonic() - started) * 1000, 1)


def short_name(path):
    return path.replace('\\', '/').removeprefix('corpus/')


def wire_evidence(messages, sources):
    # The browser's question itself can repeat a heading. Count it only after
    # a real evidence header carrying the source document in the sent prompt.
    blocks = {}
    names = {source['index']:short_name(source['doc_name']) for source in sources}
    pattern = r'(?m)^\[Источник (\d+)(?: \| [^\]\n]+)?\][ \t]*$'
    for message in messages:
        content = message.get('content')
        if not isinstance(content, str):
            continue
        headers = list(re.finditer(pattern, content))
        for index, header in enumerate(headers):
            name = names.get(int(header[1]))
            if name is None:
                continue
            end = headers[index + 1].start() if index + 1 < len(headers) else len(content)
            blocks.setdefault(name, []).append(normalized(content[header.end():end]))
    return blocks


def matching_sources(expected, by_document):
    return sorted(name for name, quote in expected.items()
                  if any(normalized(quote) in text for text in by_document.get(name, [])))


def local_metrics(rows):
    result = {}
    for kind in sorted({row['kind'] for row in rows}):
        group = [row for row in rows if row['kind'] == kind]
        ranks = [(row, {name:rank for rank, name in enumerate(row['hits'], 1)}) for row in group]
        result[kind] = {'queries':len(group), 'median_ms':round(statistics.median(row['ms'] for row in group), 2)}
        if kind == 'absent':
            result[kind]['empty'] = sum(not row['hits'] for row in group)
            result[kind]['no_literal_matches'] = sum(not row['literal'] for row in group)
            continue
        result[kind].update({
            'recall@10':round(statistics.mean(len(row['expected'].keys() & ranks.keys()) / len(row['expected'])
                                              for row, ranks in ranks), 4),
            'mrr@10':round(statistics.mean(1 / min((ranks[name] for name in row['expected'] if name in ranks), default=float('inf'))
                                           for row, ranks in ranks), 4),
            'all_sources@10':sum(row['expected'].keys() <= ranks.keys() for row, ranks in ranks),
            'all_quotes@3':sum(row['expected'].keys() <= set(row['quotes']) for row in group),
        })
    return result


def local_weight_metrics(database, cases):
    """Change only the field weights, on the same extracted SQLite text."""
    output = {}
    with sqlite3.connect(database) as db:
        for weights in [(10,4,2,1), (3,1,1,1), (1,1,1,1), (0,0,0,1)]:
            rows = []
            for kind, question, expected in cases:
                if kind not in {'exact', 'heading', 'clutter'}:
                    continue
                terms = re.findall(r'[^\W_]+(?:[-_][^\W_]+)*', question)
                expression = ' AND '.join(f'"{term}"' + ('' if any(ch.isnumeric() for ch in term) else '*') for term in terms)
                hits = db.execute('''SELECT rel_path FROM files_fts
                    WHERE files_fts MATCH ? ORDER BY bm25(files_fts, ?, ?, ?, ?), rowid LIMIT 10''',
                    (expression, *weights)).fetchall()
                rows.append({'kind':kind, 'expected':expected, 'hits':[hit[0] for hit in hits], 'quotes':[], 'ms':0})
            metrics = local_metrics(rows)
            for group in metrics.values():
                del group['all_quotes@3'], group['median_ms']
            output[','.join(map(str, weights))] = metrics
    return output


def test_local_search_corpus(gateway, tmp_path):
    """Compare builds by running the same ordinary folder API against each."""
    client, _, directory = gateway
    base = '/folders/api'
    root = tmp_path / 'corpus'
    docs = frozen_docs(root)
    cases = cases_for(docs)
    supplements = {
        '0001.txt':'Паспорт установки. Теплопроизводительность 142 кВт. Марка КТ-17.',
        '0002.txt':'Экспликация помещений насосной. Вентиляция корпуса НР-31.',
        '0003.txt':'Клапаны вентиляции рассчитаны на давление 617 Па.',
        'теплопроизводительность установки КТ-170.txt':'Устаревшая обложка без характеристик.',
        'экспликация помещений насосной.txt':'Письмо отправителю о передаче проекта.',
        'Копия копии финал.txt':'Комплект на проверку. Страница оставлена пустой.',
    }
    for name, body in supplements.items():
        (root / name).write_text(body, encoding='utf-8')
    cases.extend([
        ('clutter', 'теплопроизводительность установки КТ-17', {'0001.txt':'142 кВт'}),
        ('clutter', 'экспликация помещений насосной', {'0002.txt':'НР-31'}),
        ('clutter', 'клапаны вентиляции давление', {'0003.txt':'617 Па'}),
        ('typo', 'теплопроизвдительность', {'0001.txt':'142 кВт'}),
        ('typo', 'экспликацыя помешений', {'0002.txt':'НР-31'}),
        ('morphology', 'производительности теплоустановок', {'0001.txt':'142 кВт'}),
        ('morphology', 'клапанов вентиляционных', {'0003.txt':'617 Па'}),
    ])
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').raise_for_status().json()['phase'] == 'ready', timeout=60)
    rows = []
    for kind, question, expected in cases:
        response, elapsed = duration(client.get, base + '/search', params={'q':question, 'limit':10})
        hits = response.raise_for_status().json()['hits']
        quotes = {}
        if kind not in {'heading', 'absent'}:
            for hit in hits[:3]:
                answer = client.post(base + f'/file/{hit["id"]}/ask', json={'question':question}).raise_for_status().json()
                quotes[hit['rel_path']] = [normalized(quote['text']) for quote in answer['citations']]
        rows.append({'kind':kind, 'question':question, 'expected':expected, 'ms':elapsed,
            'hits':[hit['rel_path'] for hit in hits], 'literal':any(hit['match_kind'] != 'semantic' for hit in hits),
            'quotes':matching_sources(expected, quotes)})
    summary = local_metrics(rows)
    weights = local_weight_metrics(directory / 'state/storage/folder-workspace/index.sqlite', cases)
    output = Path(os.environ.get('LES_SEARCH_MEASUREMENT', str(tmp_path / 'local-search.json')))
    output.write_text(json.dumps({'summary':summary, 'weights':weights, 'cases':rows}, ensure_ascii=False, indent=2) + '\n')
    print(json.dumps({'summary':summary, 'weights':weights}, ensure_ascii=False, indent=2))


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_scaled_docs(native_turn, tmp_path):
    t = native_turn
    client = t.client
    client.timeout = httpx.Timeout(30.0)
    local = '/folders/api'
    root = tmp_path / 'corpus'
    docs = frozen_docs(root)
    cases = cases_for(docs)
    print(f'Frozen corpus: {len(docs)} docs, {len(cases)} queries.', flush=True)
    with embedding_service(t, tmp_path) as model:
        client.post(local + '/switch-root', json={'path':str(root)}).raise_for_status()
        def folder_ready():
            status = client.get(local + '/status').raise_for_status().json()
            return status if status['phase'] == 'ready' and status['total_files'] == len(docs) else None

        ready = wait_for(folder_ready, timeout=30)
        dataset = client.post('/api/rag/datasets', json={'name':'Frozen documentation benchmark'}).raise_for_status().json()['id']
        job = client.post('/api/rag/index-external', json={'path':str(root),'dataset_id':dataset,
                          'background':True}).raise_for_status().json()['intake_job_id']
        last = None

        def finished():
            nonlocal last
            item = client.get('/api/light/intake', params={'id':job}).raise_for_status().json()
            count = item.get('indexed', 0) or 0
            state = (item.get('status'), count // 25 * 25, item.get('failed'), item.get('reason_code'))
            if state != last:
                print('Index:', state, flush=True)
                last = state
            assert item.get('status') != 'failed', item
            return item if item.get('status') == 'completed' else None

        index, index_ms = duration(wait_for, finished, timeout=600)
        assert index.get('indexed') == len(docs), index
        rows = []
        output = Path(os.environ.get('LES_SEARCH_MEASUREMENT', str(tmp_path / 'measurement.json')))
        partial_output = output.with_suffix('.jsonl')
        partial_output.write_text('', encoding='utf-8')
        for number, (kind, question, expected) in enumerate(cases, 1):
            response, local_ms = duration(client.get, local + '/search', params={'q':question,'limit':10})
            hits = response.raise_for_status().json()['hits']
            local_names = [hit['rel_path'] for hit in hits]
            response, rag_ms = duration(client.post, '/api/rag/sources/call', json={'tool':'search_sources','args':{
                'q':question,'dataset_ids':[dataset],'view':'passages','limit':30}})
            passages = response.raise_for_status().json()['result'].get('passages', [])
            rag_names = list(dict.fromkeys(short_name(passage['source']['doc_name']) for passage in passages))
            indexed_evidence = {}
            for passage in passages:
                name = short_name(passage['source']['doc_name'])
                indexed_evidence.setdefault(name, []).append(normalized(passage['text']))

            local_quotes = {}
            if kind in ('exact', 'paraphrase', 'two_docs'):
                for hit in hits[:3]:
                    reply = client.post(local + f'/file/{hit["id"]}/ask',
                                        json={'question':question}).raise_for_status().json()
                    local_quotes[hit['rel_path']] = [normalized(citation['text']) for citation in reply['citations']]

            row = {'id':number,'kind':kind,'question':question,'expected':expected,
                   'local':local_names,'rag':rag_names,'local_quote':matching_sources(expected, local_quotes),
                   'rag_passage':matching_sources(expected, indexed_evidence),'local_ms':local_ms,'rag_ms':rag_ms}
            if kind in ('exact', 'paraphrase', 'two_docs'):
                before = len(t.seen)
                t.scripts.append({'text':'Ответ контролируемого сервиса для измерения доставки.'})
                response, chat_ms = duration(client.post, '/api/chat', json={'question':question,'mode':'search',
                    'retrieval_mode':'indexed','scope':{'scope_type':'datasets','dataset_ids':[dataset]}})
                reply = response.json()
                if not response.is_success:
                    row['chat_error'] = reply.get('code', str(response.status_code))
                    if len(t.seen) == before:
                        t.scripts.pop()
                provider_calls = t.seen[before:]
                row['chat_ms'] = chat_ms
                wire = wire_evidence(provider_calls[0]['messages'], reply.get('source_map', [])) if provider_calls else {}
                row['delivered'] = matching_sources(expected, wire)
                row['wire_sources'] = len(wire)
                row['provider_calls'] = len(provider_calls)
            rows.append(row)
            with partial_output.open('a', encoding='utf-8') as stream:
                stream.write(json.dumps(row, ensure_ascii=False) + '\n')
            if number % 20 == 0:
                print(f'Queries: {number}/{len(cases)}', flush=True)
        qroot = t.state / 'qdrant/storage'
        qfiles = [file for file in qroot.rglob('*') if file.is_file()]
        result = {'revision':CORPUS_REVISION,'model':model,'documents':len(docs),
                  'corpus_bytes':sum(len(body.encode('utf-8')) for body in docs.values()),
                  'local_bytes':ready['db_bytes'],'qdrant_bytes':sum(file.stat().st_size for file in qfiles),
                  'qdrant_on_disk_bytes':sum(file.stat().st_blocks * 512 for file in qfiles),
                  'index_ms':index_ms,'rows':rows}
        output.write_text(json.dumps(result,ensure_ascii=False,indent=2) + '\n',encoding='utf-8')
        print(f'Saved {len(rows)} outcomes.', flush=True)
