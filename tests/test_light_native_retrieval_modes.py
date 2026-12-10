"""The three chat strategies share the index and deliver grounded source maps."""
from datetime import datetime, timezone
import json
import re
import os
import hashlib
import sqlite3
import time

import pytest

from proxy.services.model_connection_contracts import (
    CapabilityName, CapabilityObservation, CapabilitySnapshot, CapabilityState, ConnectionLocality, ConnectionRole,
)
from tests.test_light_native_api import wait_for
from tests.test_light_native_chat_turn import native_turn
from tests.pdf_fixtures import write_pdf


def source_excerpt_reply(body):
    """A numeric mock selects delivered evidence instead of inventing its values."""
    text='\n'.join(message.get('content') or '' for message in body['messages'])
    reference=re.search(r'\[Фрагмент (S\d+)\]',text)
    if reference:
        address = reference[1]
    else:
        header = re.search(r'(?m)^\[Источник (\d+) \| [^\]\n]+\]\n(?=\S)', text)
        assert header, 'No admitted excerpt reached the model'
        address = 'S'+header[1]
    return {'text':json.dumps({'answerable':True,'rows':[address],'sums':[]})}

@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_project_table_labels_and_cells_reach_chat_from_index(native_turn, tmp_path):
    from openpyxl import Workbook

    turn = native_turn
    root = tmp_path / 'project table'
    root.mkdir()
    book = Workbook()
    sheet = book.active
    sheet.title = 'Ведомость АР'
    sheet.append(['№ помещения', 'Наименование помещения', 'Площадь, м²'])
    sheet.append([101, 'Контрольный тамбур', 12.75])
    book.save(root / 'rooms.xlsx')
    client = turn.client
    dataset = client.post('/api/rag/datasets',json={'name':'Контроль проектной таблицы'}).raise_for_status().json()['id']
    job = client.post('/api/rag/index-external',json={
        'path':str(root), 'dataset_id':dataset, 'background':True,
    }).raise_for_status().json()['intake_job_id']
    wait_for(lambda: client.get('/api/light/intake',params={'id':job}).raise_for_status().json().get('status') == 'completed', timeout=50)
    query = 'Экспликация помещений: контрольный тамбур'
    result = client.post('/api/rag/sources/call',json={'tool':'search_sources','args':{
        'q':query, 'dataset_ids':[dataset], 'view':'passages',
    }}).raise_for_status().json()
    rows = result['result']['passages']
    assert any('12.75' in row['text'] and row['source']['project_data']['table_types'] == ['room_schedule']
               and row['source']['row'] == 2 for row in rows)
    turn.scripts.append({'text':'Ответ контролируемого провайдера.'})
    client.post('/api/chat',json={'question':query,'mode':'search','retrieval_mode':'indexed',
        'scope':{'scope_type':'datasets','dataset_ids':[dataset]}}).raise_for_status()
    wire = json.dumps(turn.seen[-1]['messages'], ensure_ascii=False)
    assert 'Экспликация помещений' in wire and 'Контрольный тамбур' in wire and '12.75' in wire


def test_source_api_distinguishes_unready_index_from_empty_evidence_without_calling_chat(native_turn):
    t=native_turn
    name='Same display name is not an ID'
    dataset=t.client.post('/api/rag/datasets',json={'name':name}).raise_for_status().json()['id']
    route='/api/rag/sources/call'
    result=t.client.post(route,json={'tool':'search_sources','args':{'q':'query','dataset_ids':[dataset]}})
    assert result.status_code==503 and result.json()['code']=='SOURCE_INDEX_NOT_READY'
    catalog=t.client.post(route,json={'tool':'search_sources','args':{'q':'query','view':'documents','dataset_ids':[dataset]}}).raise_for_status()
    assert catalog.headers['x-les-handler']=='rust.sources'
    assert catalog.json()['result']['documents']==[] and catalog.json()['sources']==[]
    rejected=t.client.post(route,json={'tool':'search_sources','args':{'q':'query','dataset_ids':[name]}})
    assert rejected.status_code==403 and rejected.json()['code']=='TOOL_SCOPE_VIOLATION'
    assert not t.seen, 'Source discovery must not request an answer model'


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_forest_search_across_datasets_and_indexed_word_preview(native_turn, tmp_path):
    from docx import Document

    t = native_turn
    word = tmp_path / 'word'
    text = tmp_path / 'text'
    word.mkdir()
    text.mkdir()
    original = word / 'pressure.docx'
    document = Document()
    document.add_paragraph('INDEX_INSPECTOR Control pressure 17.25 kPa is required.')
    document.save(original)
    digest = hashlib.sha256(original.read_bytes()).hexdigest()
    (text / 'spec.txt').write_text('INDEX_INSPECTOR Control pressure 42.75 kPa is recorded.', encoding='utf-8')

    ids = []
    for folder in (word, text):
        dataset = t.client.post('/api/rag/datasets', json={'name': folder.name}).raise_for_status().json()['id']
        ids.append(dataset)
        job = t.client.post('/api/rag/index-external', json={
            'path': str(folder), 'dataset_id': dataset, 'background': True,
        }).raise_for_status().json()['intake_job_id']
        wait_for(lambda: t.client.get('/api/light/intake', params={'id': job}).json().get('status') == 'completed', timeout=50)

    route = '/api/rag/sources/call'
    result = t.client.post(route, json={'tool': 'search_sources', 'args': {
        'q': 'INDEX_INSPECTOR Control pressure', 'view': 'passages', 'limit': 10,
    }}).raise_for_status().json()['result']
    assert {p['source']['dataset_id'] for p in result['passages']} == set(ids)
    word_id = next(p['source']['doc_id'] for p in result['passages'] if p['source']['dataset_id'] == ids[0])

    replacement = Document()
    replacement.add_paragraph('A newer original that was never indexed.')
    replacement.save(original)
    indexed = t.client.post(route, json={'tool': 'read_source', 'args': {
        'dataset_id': ids[0], 'doc_id': word_id, 'source_sha256': digest, 'view': 'indexed',
    }}).raise_for_status().json()['result']
    assert indexed['document_fragments'] > 0
    assert any('17.25 kPa' in p['text'] for p in indexed['passages'])
    assert not any('never indexed' in p['text'] for p in indexed['passages'])
    assert not t.seen


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_long_original_pdf_page_is_read_as_bounded_units_without_selecting_a_file(native_turn,tmp_path):
    from contextlib import closing
    from qdrant_client import QdrantClient,models
    t=native_turn;folder=tmp_path/'documents';folder.mkdir()
    lines=[]
    for column in range(4):
        for row in range(120):
            text=f'C{column}R{row:03} evidence control value 17.25 engineering unit pcs.'
            if (column,row)==(3,119):text='UNIQUE_LONG_TARGET pressure 117.250 kPa exact final row.'
            lines.append(f'BT /F1 6 Tf 1 0 0 1 {10+column*295} {1580-row*12.5} Tm ({text}) Tj ET')
    path=write_pdf(folder/'columns.pdf',['\n'.join(lines).encode('ascii')],page_size=(1200,1600))
    dataset=t.client.post('/api/rag/datasets',json={'name':'Long original page'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=60)
    # Mark layout uncertain, not text fabricated: the reader must open the
    # real PDF and recover its late text rather than trusting index wording.
    with closing(QdrantClient(url=t.env['LES_LIGHT_QDRANT_URL'],api_key=t.env['LES_LIGHT_QDRANT_API_KEY'],check_compatibility=False)) as client:
        collection=client.get_collections().collections[0].name
        client.set_payload(collection,payload={'table_projection_warning':'PDF_TABLE_SOURCE_MISMATCH'},
            points=models.Filter(must=[models.FieldCondition(key='dataset_id',match=models.MatchValue(value=dataset))]),wait=True)
    answer=t.client.post('/api/rag/sources/call',json={'tool':'search_sources','args':{
        'q':'Find UNIQUE_LONG_TARGET pressure.','dataset_ids':[dataset],'view':'context','max_chars':12000}}).raise_for_status().json()
    passages=answer['result']['passages'];found=[p for p in passages if 'UNIQUE_LONG_TARGET' in p['text']]
    assert found and '117.250' in found[0]['text']
    assert not any(f['code']=='SOURCE_ATOMIC_UNIT_OVERFLOW' for f in answer['result'].get('read_failures',[]))
    for p in found:
        source=p['source']
        assert source['page']==1 and '#page=1' in source['url']
        assert source['evidence_kind']=='physical_pdf_unit' and source['page_text_complete'] is False
        assert source['reading_unit_sha256']==hashlib.sha256(p['text'].encode()).hexdigest()
        assert source.get('offset') is None and source.get('next_offset') is None
        assert source['read_offset']>16000
        original=t.client.post('/api/rag/sources/call',json={'tool':'read_pdf_source','args':{
            'doc_id':source['doc_id'],'source_sha256':source['source_sha256'],'page':1,
            'offset':source['read_offset'],'view_sha256':source['view_sha256'],'max_chars':12000}}).raise_for_status().json()
        assert 'UNIQUE_LONG_TARGET pressure 117.250' in original['result']['text']
    assert not t.seen,'Source reading must not require an answer model'
    write_pdf(path,['Changed original revision.'])
    changed=t.client.post('/api/rag/sources/call',json={'tool':'search_sources','args':{
        'q':'Find UNIQUE_LONG_TARGET pressure.','dataset_ids':[dataset],'view':'context','max_chars':12000}})
    # Source tools expose an original-version conflict as 409, including the
    # PDF reader's specific cause; it must never become a successful answer.
    assert changed.status_code==409 and changed.json()['code']=='PDF_REVISION_CHANGED'


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_word_revision_is_rechecked_after_model_completion_before_answer_publication(native_turn,tmp_path):
    from docx import Document
    t=native_turn;folder=tmp_path/'documents';folder.mkdir();path=folder/'source.docx'
    doc=Document();doc.add_paragraph('REVISION_TARGET capacity 17.25 kW is required.');doc.save(path)
    dataset=t.client.post('/api/rag/datasets',json={'name':'Final Word revision guard'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer_then_replace(body):
        text=json.dumps(body['messages'],ensure_ascii=False)
        address=re.search(r'(S\d+P\d+) REVISION_TARGET',text)
        assert address,'The old original was not actually delivered'
        replacement=Document();replacement.add_paragraph('REVISION_TARGET capacity 117.250 kW changed.');replacement.save(path)
        return {'text':json.dumps({'answerable':True,'rows':[address[1]],'sums':[]})}
    t.scripts.append(answer_then_replace)
    answer=t.client.post('/api/chat',json={'question':'Find REVISION_TARGET capacity.','mode':'search','retrieval_mode':'push',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert answer.status_code==503 and answer.json()['code']=='SOURCE_REVISION_CHANGED',answer.text
    assert len(t.seen)==1
    with sqlite3.connect(t.database) as db:
        assert db.execute('select error_code from les_chat_runs order by rowid desc limit 1').fetchone()[0]=='SOURCE_REVISION_CHANGED'


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_mixed_page_prose_can_be_selected_without_copying_an_unrelated_table(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    first='MIXED_TEXT_ANCHOR The requested location has capacity 17.35 kW.'
    (folder/'mixed.md').write_text(first+'\n\n|Equipment|Quantity|\n|---|---|\n|Unrelated pump|29|\n\nMIXED_TEXT_ANCHOR A separate continuation has length 42.75 m.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Mixed source evidence'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer(body):
        text=json.dumps(body['messages'],ensure_ascii=False)
        found=re.search(r'(S\d+P\d+) MIXED_TEXT_ANCHOR The requested location',text)
        return {'text':json.dumps({'answerable':True,'rows':[found[1] if found else 'S1P3'],'sums':[]})}
    t.scripts.append(answer)
    response=t.client.post('/api/chat',json={'question':'Find the MIXED_TEXT_ANCHOR location capacity.','mode':'search','retrieval_mode':'push',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert response.status_code==200,response.text
    result=response.json()
    assert first in result['answer'] and 'Unrelated pump' not in result['answer'] and '42.75' not in result['answer']
    proof=result['artifact']['table_facts']['rows'][0]
    assert proof['kind']=='source_excerpt' and proof['paragraph_line']>0 and 'P' in proof['address']
    # Retrieval order is independent of the model's selected evidence address.
    selected=[s for s in result['source_map'] if s['index']==proof['source_index']]
    assert len(selected)==1 and selected[0]['quote']==proof['cells'][0]
    assert f"[Источник {proof['source_index']}]" in result['answer']
    assert all('quote' not in s for s in result['source_map'] if s['index']!=proof['source_index'])


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
@pytest.mark.parametrize('query',[True,False])
def test_read_source_admits_relevance_before_presentation_order(native_turn,tmp_path,query):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    write_pdf(folder/'source.pdf',['ANCHOR background. '+('boring '*35),
        'ANCHOR BOUNDARY_CONFIRMED late value 17.35 kW. '+('proof '*22)])
    dataset=t.client.post('/api/rag/datasets',json={'name':'Reader admission'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    with sqlite3.connect(t.database) as db:doc=db.execute('SELECT id FROM documents WHERE dataset_id=?',[dataset]).fetchone()[0]
    args={'doc_id':doc,'limit':16,'max_chars':350}
    if query:args['q']='ANCHOR BOUNDARY_CONFIRMED'
    t.scripts.extend([{'tool':'read_source','args':args},source_excerpt_reply])
    result=t.client.post('/api/chat',json={'question':'Read the requested source passage.','mode':'search','retrieval_mode':'pull',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    passages=result['artifact']['tool_results'][0]['result']['passages']
    assert len(passages)==1
    assert passages[0]['source']['page']==(2 if query else 1)
    assert ('BOUNDARY_CONFIRMED' in result['answer'])==query
    assert result['source_map'][0]['page']==(2 if query else 1)
    assert len(t.seen)==2


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_initial_candidate_coverage_is_visible_without_changing_rrf_scores(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    (folder/'first.txt').write_text('ANCHOR meter north controlled value 17.35 kW.',encoding='utf-8')
    (folder/'second.txt').write_text('ANCHOR meter south controlled value 29.50 kW.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Independent retriever coverage'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    t.scripts.append(source_excerpt_reply)
    result=t.client.post('/api/chat',json={'question':'Find the ANCHOR meter values.','mode':'search','retrieval_mode':'hybrid',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    prefetch=result['retrieval_trace']['prefetch']
    assert prefetch['fusion']=='rrf'
    trace=prefetch['fusion_trace'];assert trace
    heads=[p['id'] for p in trace if any(c['rank']==1 for c in p['provenance']['channels'])]
    assert set(heads)<={p['id'] for p in trace[:2]}
    assert [p['provenance']['selection_rank'] for p in trace]==list(range(1,len(trace)+1))
    for p in trace:
        assert p['provenance']['head_coverage']=='complete'
        expected=sum(1/(10+c['rank']-1) for c in p['provenance']['channels'])
        assert p['score']==pytest.approx(expected)
    assert result['artifact']['validation']=='source_rows_verified'


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_releasing_schema_space_does_not_turn_qualitative_reading_into_a_table_task(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    (folder/'proof.txt').write_text('QUALITATIVE_ANCHOR controlled qualitative evidence.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Qualitative continuation'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    with sqlite3.connect(t.database) as db:doc=db.execute('SELECT id FROM documents WHERE dataset_id=?',[dataset]).fetchone()[0]
    def answer(body):
        assert not body.get('tools')
        text=json.dumps(body['messages'],ensure_ascii=False)
        assert 'controlled qualitative evidence' in text
        assert 'table_selection_error' not in text
        assert 'верни JSON rows' not in text
        return {'text':'Controlled qualitative evidence [Источник 1]'}
    t.scripts.extend([{'tool':'read_source','args':{'doc_id':doc,'q':'QUALITATIVE_ANCHOR '*150,'max_chars':400}},answer])
    response=t.client.post('/api/chat',json={'question':'Read QUALITATIVE_ANCHOR. '+('Preserve the current source context. '*95),
        'mode':'search','retrieval_mode':'pull','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert response.status_code==200,response.text
    result=response.json()
    assert len(t.seen)==2 and result['retrieval_trace']['answer_window_retry'] is True
    assert result['retrieval_trace']['contexts'][-1]['table_selection'] is False
    assert result['answer']=='Controlled qualitative evidence [Источник 1]'


@pytest.mark.parametrize('native_turn',['rag-small'],indirect=True)
def test_actual_read_continuation_can_close_schema_space_before_provider_request(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    (folder/'proof.txt').write_text('BUDGET_ANCHOR controlled value 17.35 kW.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Actual continuation budget'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    with sqlite3.connect(t.database) as db:doc=db.execute('SELECT id FROM documents WHERE dataset_id=?',[dataset]).fetchone()[0]
    query='BUDGET_ANCHOR '*180
    def answer(body):
        assert not body.get('tools')
        assert 'BUDGET_ANCHOR controlled value 17.35 kW.' in json.dumps(body['messages'])
        return source_excerpt_reply(body)
    t.scripts.extend([{'tool':'read_source','args':{'doc_id':doc,'q':query,'max_chars':400}},answer])
    result=t.client.post('/api/chat',json={'question':'Read BUDGET_ANCHOR. '+('Preserve the current source context. '*95),
        'mode':'search','retrieval_mode':'pull','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert len(t.seen)==2 and not t.scripts
    assert result['retrieval_trace']['answer_window_retry'] is True
    # Empty [] tool framing still costs one token; no schema remains.
    assert result['retrieval_trace']['contexts'][-1]['schema_reserved_tokens']==1
    assert result['artifact']['validation']=='source_rows_verified'
    recorded=result['artifact']['tool_results'][0]['inputs'][0]['arguments']['q']
    assert recorded=={'prefix':query[:2048],'sha256':hashlib.sha256(query.encode()).hexdigest(),'truncated':True}
    assert all(c['context']['included_tokens']<=c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_search_reads_a_fitting_document_across_page_parents_without_a_file_hint(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'documents';folder.mkdir()
    # Each page is a distinct parent. A fitting document must survive context
    # admission without early per-file seed caps or a filename in the question.
    pages=[f'ANCHOR pressure schedule. Physical sheet {i}. Measured value TOKEN_{i:02d}.' for i in range(1,13)]
    write_pdf(folder/'schedule.pdf',pages)
    dataset=t.client.post('/api/rag/datasets',json={'name':'Page boundaries'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer(body):
        text='\n'.join(m['content'] for m in body['messages'])
        assert all(f'TOKEN_{i:02d}' in text for i in range(1,13)), 'Fitting continuation pages were discarded'
        return {'text':'Schedule read [Источник 1]'}
    t.scripts.append(answer)
    result=t.client.post('/api/chat',json={'question':'Read the ANCHOR pressure schedule and its continuation.',
        'mode':'search','retrieval_mode':'push','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert {s['page'] for s in result['source_map']}==set(range(1,13))
    assert all(f"#page={s['page']}" in s['url'] for s in result['source_map'])
    assert len(t.seen)==1 and not result['artifact']['tool_results']
    policy=result['retrieval_trace']['prefetch']['selection_policy']
    assert policy['navigation_requested'] is False
    assert policy['seed_limit']==64 and policy['per_document_seed_limit'] is None
    assert policy['eligible_candidates']>=12 and policy['hydrated_candidates']>=12
    assert all(c['context']['included_tokens']<=c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_document_expansion_rejects_a_continuation_from_a_different_revision(native_turn,tmp_path):
    from contextlib import closing
    from qdrant_client import QdrantClient,models
    t=native_turn;folder=tmp_path/'documents';folder.mkdir()
    write_pdf(folder/'schedule.pdf',[f'ANCHOR schedule page {i}. Controlled value {i}.' for i in range(1,13)])
    dataset=t.client.post('/api/rag/datasets',json={'name':'Pinned continuation'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    with closing(QdrantClient(url=t.env['LES_LIGHT_QDRANT_URL'],api_key=t.env['LES_LIGHT_QDRANT_API_KEY'],check_compatibility=False)) as client:
        collection=client.get_collections().collections[0].name
        rows,_=client.scroll(collection,scroll_filter=models.Filter(must=[models.FieldCondition(key='dataset_id',match=models.MatchValue(value=dataset))]),limit=100)
        tail=[r.id for r in rows if r.payload.get('page')==12 and r.payload.get('node_role')!='navigation']
        assert tail
        client.set_payload(collection,payload={'source_sha256':'0'*64},points=tail,wait=True)
    response=t.client.post('/api/chat',json={'question':'Read the ANCHOR schedule and its continuation.',
        'mode':'search','retrieval_mode':'push','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert response.status_code==503 and response.json()['code']=='INDEX_CHANGED_DURING_SEARCH'
    assert not t.seen
    with sqlite3.connect(t.database) as db:
        answer,artifact=db.execute('SELECT answer,artifact_json FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()
    assert answer=='' and json.loads(artifact)['error']['code']=='INDEX_CHANGED_DURING_SEARCH'


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_fitting_continuation_is_not_cut_at_a_fixed_six_thousand_characters(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'documents';folder.mkdir()
    pages=[f'WINDOW_ANCHOR schedule page {i}. '+('Original document content. '*27)+f' END_TOKEN_{i:02d}.' for i in range(1,11)]
    assert 6000<sum(map(len,pages))<12000
    write_pdf(folder/'schedule.pdf',pages)
    dataset=t.client.post('/api/rag/datasets',json={'name':'Model-sized reading window'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer(body):
        text=json.dumps(body['messages'])
        assert all(f'END_TOKEN_{i:02d}' in text for i in range(1,11))
        return {'text':'Whole fitting schedule read [Источник 1]'}
    t.scripts.append(answer)
    result=t.client.post('/api/chat',json={'question':'Read the WINDOW_ANCHOR schedule and its continuation.',
        'mode':'search','retrieval_mode':'push','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert {s['page'] for s in result['source_map']}==set(range(1,11))
    assert len(t.seen)==1 and not result['artifact']['tool_results']
    assert all(c['context']['included_tokens']<=c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])


def source_read(t, dataset, suffix):
    with sqlite3.connect(t.database) as db:
        document=db.execute('SELECT id FROM documents WHERE dataset_id=? AND file_name LIKE ?',
                            [dataset,'%'+suffix]).fetchone()[0]
    return {'tool':'read_source','args':{'doc_id':document,'limit':1}}


@pytest.mark.parametrize('native_turn', ['rag', 'rag-small'], indirect=True)
def test_unread_documents_remain_reachable_without_a_separate_model_selector(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    for i in range(12):
        (folder/f'source_{i}.txt').write_text(f'POOL_ANCHOR original record. CONTENT_ONLY_{i}_END.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Pool navigation'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    chosen={}
    def read_later_document(body):
        delivered=json.dumps(body['messages'])
        assert 'SOURCE_DOCUMENT_SELECTION' not in delivered
        chosen['initial_markers']={i for i in range(12) if f'CONTENT_ONLY_{i}_END' in delivered}
        assert 0<len(chosen['initial_markers'])<12
        assert 'read_source' in {tool['function']['name'] for tool in body['tools']}
        for message in body['messages']:
            content=message.get('content') or ''
            for marker in re.finditer(r'"candidate_documents"\s*:',content):
                cards,_=json.JSONDecoder().raw_decode(content[marker.end():].lstrip())
                if not isinstance(cards,dict):continue
                assert cards['evidence_admissible'] is False and cards['total']==12
                assert len(cards['documents'])==12
                for card in reversed(cards['documents']):
                    label=card['title'].rsplit(' / ',1)[-1]
                    number=int(re.fullmatch(r'source_(\d+)\.txt',label)[1])
                    if number not in chosen['initial_markers']:
                        chosen.update(card,number=number)
                        return {'tool':'read_source','args':{'doc_id':chosen['doc_id']}}
        raise AssertionError('The searched document pool was hidden from the reader')
    def answer(body):
        text='\n'.join(m.get('content') or '' for m in body['messages'])
        number=chosen['number']
        assert f'CONTENT_ONLY_{number}_END' in text
        assert all(f'CONTENT_ONLY_{i}_END' in text for i in chosen['initial_markers'])
        assert all(f'CONTENT_ONLY_{i}_END' not in text for i in range(12) if i!=number and i not in chosen['initial_markers'])
        fragments=re.split(r'(?m)^\[Источник (\d+) \| [^\]\n]+\]\n',text)
        index=next(int(fragments[i]) for i in range(1,len(fragments),2)
                   if f'CONTENT_ONLY_{number}_END' in fragments[i+1])
        chosen['index']=index
        return {'text':f'The record says CONTENT_ONLY_{number}_END. [Источник {index}]'}
    before=len(t.embeddings.calls)
    t.scripts.extend([read_later_document,answer])
    result=t.client.post('/api/chat',json={'question':'Read the POOL_ANCHOR original record.',
        'mode':'search','retrieval_mode':'hybrid','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert len(t.seen)==2 and len(t.embeddings.calls)==before+1
    assert len(result['retrieval_trace']['prefetch']['candidate_documents'])==12
    assert chosen['doc_id'] in {s['doc_id'] for s in result['source_map']}
    assert len(result['source_map'])==len(chosen['initial_markers']|{chosen['number']})
    assert result['retrieval_trace']['citation_check']['linked']==[chosen['index']]
    assert {s['doc_id'] for s in result['source_map'] if s['index']==chosen['index']}=={chosen['doc_id']}
    assert [r['tool'] for r in result['artifact']['tool_results']]==['read_source']


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_tool_budget_allows_bounded_passages_with_their_citation_and_receipt_arrays(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    for i in range(9):
        (folder/f'{i}.txt').write_text(f'RECEIPT_POOL original record {i}.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Bounded result identities'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    t.scripts.extend([{'tool':'search_sources','args':{'q':'RECEIPT_POOL','limit':9,'max_chars':4000}},
                      {'text':'Bounded original records [Источник 1]'}])
    result=t.client.post('/api/chat',json={'question':'Read RECEIPT_POOL originals.',
        'mode':'search','retrieval_mode':'pull','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    raw=result['artifact']['tool_results'][0]
    assert raw['status']=='ok' and raw['execution']['code']=='TOOL_OK'
    assert len(raw['result']['passages'])==9 and len(raw['sources'])==9
    assert len(raw['result']['read_receipt']['point_ids'])==9
    # Each factual hit also has a source, a receipt ID and a navigation card.
    nested_items=sum(len(raw['result'][key]) for key in ('passages','candidate_documents'))+len(raw['sources'])+len(raw['result']['read_receipt']['point_ids'])
    assert nested_items>32
    assert len(t.seen)==2 and len(result['source_map'])==9


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
@pytest.mark.parametrize('mode',['search','agent'])
@pytest.mark.parametrize('numeric_error',[None,'TABLE_ROW_NOT_VISIBLE','TABLE_VALUE_INVALID'])
def test_hybrid_finishes_from_a_larger_answer_window_before_committing_partial_table_data(native_turn,tmp_path,mode,numeric_error):
    t=native_turn;folder=tmp_path/'documents';folder.mkdir()
    pages=['CONTROL_SCHEDULE\n'+'\n'.join(f'| CONTROL_PAGE_{letter} | m | 7 |' for _ in range(20)) for letter in 'ABCD']
    write_pdf(folder/'schedule.pdf',pages)
    dataset=t.client.post('/api/rag/datasets',json={'name':'Answer window'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def select_partial(body):
        text = '\n'.join(message['content'] for message in body['messages'])
        assert body['tools']
        assert not all(f'CONTROL_PAGE_{letter}' in text for letter in 'ABCD')
        return {'text':'{"answerable":false,"rows":[],"sums":[]}'}
    def select_complete(body):
        text='\n'.join(m['content'] for m in body['messages'])
        assert not body.get('tools') and all(f'CONTROL_PAGE_{letter}' in text for letter in 'ABCD')
        chosen=[]
        for letter in 'AD':
            chosen.append(next(re.match(r'(S\d+R\d+) ',line)[1] for line in text.splitlines()
                               if re.match(r'(S\d+R\d+) ',line) and f'CONTROL_PAGE_{letter}' in line))
        return {'text':json.dumps({'answerable':True,'rows':chosen,'sums':[]})}
    def select_terminal(body):
        selected=select_complete(body)
        value=json.loads(selected['text'])
        if numeric_error == 'TABLE_ROW_NOT_VISIBLE':
            value['rows'] = ['S999R1']
        elif numeric_error == 'TABLE_VALUE_INVALID':
            value['sums'] = [{'column':999,'unit_column':None}]
        return {'text':json.dumps(value)}
    t.scripts.extend([select_partial, select_terminal])
    session=t.client.post('/api/workspace/sessions',json={'title':'Saved context window'}).raise_for_status().json()['session_id']
    response=t.client.post('/api/chat',json={'question':'Read CONTROL_SCHEDULE quantities. '+('Preserve original reading context. '*105),
        'session_id':session,'mode':mode,'retrieval_mode':'hybrid','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert len(t.seen)==2 and not t.scripts, response.text[:600]
    if numeric_error:
        assert response.status_code==503 and response.json()['code']==numeric_error
        with sqlite3.connect(t.database) as db:
            answer,success,artifact=db.execute('SELECT answer,success,artifact_json FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()
        assert answer=='' and not success and json.loads(artifact)['error']['code']==numeric_error
        return
    result=response.raise_for_status().json()
    assert result['retrieval_trace']['answer_window_retry'] is True
    assert result['artifact']['tool_results']==[] and result['artifact']['validation']=='source_rows_verified'
    cited={r['source_index'] for r in result['artifact']['table_facts']['rows']}
    assert {s['page'] for s in result['source_map'] if s['index'] in cited}=={1,4}
    assert all(c['context']['included_tokens']<=c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_passage_offsets_advance_ranked_hits_and_report_exhaustion(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    for name in ('alpha','beta','gamma'):
        (folder/f'{name}.txt').write_text(f'OFFSET_MARKER controlled {name} evidence. '*8,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Ranked search pages'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def cite_delivered_passage(body):
        text = '\n'.join(message['content'] for message in body['messages']
                         if isinstance(message.get('content'), str))
        if '[Фрагмент S' in text:
            return source_excerpt_reply(body)
        visible = re.search(r'(?m)^\[Источник (\d+) \|', text)
        assert visible, 'No paginated evidence reached the model'
        return {'text':f'Retrieved controlled evidence [Источник {visible[1]}]'}
    t.scripts.extend([{'calls':[{'tool':'search_sources','args':{'q':'OFFSET_MARKER','view':'passages','limit':1,'offset':i}} for i in range(4)]},
                      cite_delivered_passage, cite_delivered_passage])
    result=t.client.post('/api/chat',json={'question':'Find OFFSET_MARKER documents.',
        'mode':'search','retrieval_mode':'pull','scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    rows=[t['result'] for t in result['artifact']['tool_results']]
    assert [r['offset'] for r in rows]==[0,1,2,3]
    assert [r['total_candidates'] for r in rows]==[3]*4
    assert [r['next_offset'] for r in rows]==[1,2,None,None]
    assert len({r['passages'][0]['source']['doc_id'] for r in rows[:3]})==3
    assert rows[3]['passages']==[] and rows[3]['coverage']=='no_matches'
    assert len({r['index_revision'] for r in rows})==1
    assert len(t.seen) == 2 + int(result['retrieval_trace']['answer_window_retry'])
    assert all('fusion_trace' not in row for row in rows)


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
@pytest.mark.parametrize('tool', ['read_source', 'search_sources'])
def test_source_cursor_covers_unequal_pages_once_and_stops_at_end(native_turn, tmp_path, tool):
    t = native_turn
    folder = tmp_path / 'source'; folder.mkdir()
    pages = ['CURSOR_MARKER ALPHA ' + 'source ' * 22 + 'END_ALPHA',
             'CURSOR_MARKER BETA ' + 'source ' * 22 + 'END_BETA',
             'CURSOR_MARKER GAMMA evidence END_GAMMA',
             'CURSOR_MARKER DELTA evidence END_DELTA']
    original = write_pdf(folder / 'ordered.pdf', pages)
    digest = hashlib.sha256(original.read_bytes()).hexdigest()
    dataset = t.client.post('/api/rag/datasets', json={'name': 'Unequal source pages'}).raise_for_status().json()['id']
    job = t.client.post('/api/rag/index-external', json={'path': str(folder), 'dataset_id': dataset, 'background': True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda: t.client.get('/api/light/intake', params={'id': job}).json().get('status') == 'completed', timeout=40)
    with sqlite3.connect(t.database) as db:
        doc = db.execute('SELECT id FROM documents WHERE dataset_id=?', [dataset]).fetchone()[0]
    from contextlib import closing
    from qdrant_client import QdrantClient
    from qdrant_client.http import models
    with closing(QdrantClient(url=t.env['LES_LIGHT_QDRANT_URL'], api_key=t.env['LES_LIGHT_QDRANT_API_KEY'], check_compatibility=False)) as index:
        rows, more = index.scroll('docs', scroll_filter=models.Filter(
            must=[models.FieldCondition(key='dataset_id', match=models.MatchValue(value=dataset))],
            must_not=[models.FieldCondition(key='node_role', match=models.MatchValue(value='navigation')),
                      models.FieldCondition(key='evidence_admissible', match=models.MatchValue(value=False))]),
            limit=100, with_payload=True, with_vectors=False)
    assert more is None and len(rows) == 4
    expected_ids = {str(row.id) for row in rows}
    offsets = []
    def step(body):
        replies = []
        for message in body['messages']:
            if message.get('role') == 'tool':
                value = json.loads(message['content'])
                if value.get('tool') == tool:
                    replies.append(value)
        if replies:
            last = replies[-1]['result']
            if last['next_offset'] is None:
                return source_excerpt_reply(body)
            offset = last['next_offset']
        else:
            offset = 0
        assert offset not in offsets and len(offsets) < 5
        offsets.append(offset)
        args = {'limit': 2, 'max_chars': 250, 'offset': offset}
        args.update({'doc_id': doc} if tool == 'read_source' else {'q': 'CURSOR_MARKER', 'view': 'passages'})
        if replies:
            args['index_revision'] = last['index_revision']
        return {'tool': tool, 'args': args}
    t.scripts.extend([step] * 6)
    response = t.client.post('/api/chat', json={'question': 'Read CURSOR_MARKER source evidence.', 'mode': 'search', 'retrieval_mode': 'pull',
        'scope': {'scope_type': 'dataset', 'dataset_ids': [dataset], 'selected_sources_only': True}})
    assert response.status_code == 200, response.text
    result = response.json()
    receipts = [r['result'] for r in result['artifact']['tool_results'] if r['tool'] == tool]
    assert len(receipts) > 1 and receipts[-1]['next_offset'] is None
    assert [r['offset'] for r in receipts] == offsets
    passages = [p for r in receipts for p in r['passages']]
    identities = [p['source']['qdrant_point_id'] for p in passages]
    assert len(identities) == len(set(identities)) == 4
    assert set(identities) == expected_ids
    assert {p['source']['page'] for p in passages} == {1, 2, 3, 4}
    assert all(any(end in p['text'] for p in passages) for end in ['END_ALPHA', 'END_BETA', 'END_GAMMA', 'END_DELTA'])
    assert hashlib.sha256(original.read_bytes()).hexdigest() == digest
    assert all(r['next_offset'] == r['offset'] + len(r['passages']) for r in receipts[:-1])
    assert all(c['context']['included_tokens'] <= c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_push_supplies_verified_rust_context_without_model_tools(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'source';folder.mkdir()
    proof='Controlled source value 17.35 kW. '*8
    (folder/'proof.txt').write_text(proof,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Data-first search'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer(body):
        assert not body.get('tools') and proof.rstrip() in json.dumps(body['messages'])
        return source_excerpt_reply(body)
    t.scripts.append(answer)
    result=t.client.post('/api/chat',json={'question':'Controlled source value?','mode':'search','retrieval_mode':'push',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert len(t.seen)==1 and result['retrieval_trace']['mode']=='push'
    assert result['artifact']['tool_results']==[] and result['retrieval_trace']['prefetch']['read_receipt']['schema']=='les.indexed-read.v1'
    assert result['artifact']['validation']=='source_rows_verified' and '17.35' in result['source_map'][0]['quote']
    assert result['retrieval_trace']['contexts'][0]['schema_reserved_tokens']<10


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_source_inspection_does_not_mix_tool_selection_with_final_answer_formatting(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    (folder/'proof.txt').write_text('Controlled proof 17.35 kW. '*12,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Inspection stages'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def request_message(body):
        for m in reversed(body['messages']):
            if m['role']=='user':
                remaining=m['content'].lstrip()
                while remaining:
                    try:value,end=json.JSONDecoder().raw_decode(remaining)
                    except (ValueError,TypeError):break
                    if isinstance(value,dict) and 'question' in value:return value
                    remaining=remaining[end:].lstrip()
        raise AssertionError('Missing bound question')
    def select(body):
        question=request_message(body)
        assert question['stage']=='source_inspection' and question['source_inspection_required'] is True
        assert 'output_directive' not in question and 'response_length' not in question
        assert 'CURRENT STAGE: source inspection' in body['messages'][0]['content']
        return source_read(t,dataset,'proof.txt')
    def answer(body):
        question=request_message(body)
        assert 'stage' not in question and question['response_length']=='short'
        return source_excerpt_reply(body)
    t.scripts.extend([select,answer])
    response=t.client.post('/api/chat',json={'question':'Controlled proof?','mode':'search','retrieval_mode':'pull','response_length':'short',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert response['retrieval_trace']['source_inspection']['performed'] is True and len(t.seen)==2


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_sequential_reads_in_an_8k_window_get_bounded_portions_and_keep_durable_receipts(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'sources';folder.mkdir()
    for name in ('alpha','beta'):
        (folder/f'{name}.txt').write_text((f'{name} controlled reading. '+('Source paragraph. '*65)+'\n\n')*15,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Small window'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    reads=[source_read(t,dataset,name+'.txt') for name in ('alpha','beta')]
    for read in reads:read['args'].update(max_chars=16000,limit=16)
    def inspected(body):
        result=json.loads(next(m['content'] for m in reversed(body['messages']) if m.get('role')=='tool'))
        grant=result['result']['context_budget']
        assert grant['requested_max_chars']==16000 and 0<grant['granted_max_chars']<16000
        assert result['result']['coverage']=='bounded'
        references=result['result']['read_sources']
        assert 'passages' not in result['result']
        assert {ref['doc_id'] for ref in references}=={reads[1]['args']['doc_id']}
        text='\n'.join(message.get('content') or '' for message in body['messages'] if message.get('role')!='tool')
        excerpts=re.split(r'(?m)^\[Источник (\d+) \| [^\]\n]+\]\n',text)
        index=next(int(excerpts[i]) for i in range(1,len(excerpts),2)
                   if int(excerpts[i]) in references[0]['source_indexes'] and 'beta controlled reading' in excerpts[i+1])
        return {'text':f'Read the current beta source [Источник {index}]'}
    t.scripts.extend([*reads,inspected])
    result=t.client.post('/api/chat',json={'question':'Read the second source after the first','mode':'search','retrieval_mode':'pull',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert len(t.seen)==3
    assert all(c['context']['included_tokens']<=c['context']['input_budget_tokens'] for c in result['retrieval_trace']['contexts'])
    with sqlite3.connect(t.database) as db:
        artifact=json.loads(db.execute('SELECT artifact_json FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()[0])
    receipts=artifact['tool_results']
    assert len(receipts)==2 and all(r['result']['passages'] and r['result']['context_budget']['requested_max_chars']==16000 for r in receipts)
    assert all(r['inputs'][0]['kind']=='source_request' and r['inputs'][0]['arguments']['max_chars']==r['result']['context_budget']['granted_max_chars'] for r in receipts)


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
@pytest.mark.parametrize('mode',['push','hybrid','pull'])
def test_dataset_metadata_does_not_authorize_a_grounded_answer_and_failure_keeps_its_reason(native_turn,tmp_path,mode):
    t=native_turn;folder=tmp_path/'read-control';folder.mkdir()
    (folder/'proof.txt').write_text('Controlled reading requirement 17.35 kW.',encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Read control'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    empty=t.client.post('/api/rag/datasets',json={'name':'Metadata without source text'}).raise_for_status().json()['id']
    if mode!='push':t.scripts.append({'text':'UNSUPPORTED CONFIDENT CLAIM [Источник 1]'})
    response=t.client.post('/api/chat',json={'question':'Controlled reading requirement?','mode':'search','retrieval_mode':mode,
        'scope':{'scope_type':'dataset','dataset_ids':[empty],'selected_sources_only':True}})
    assert response.status_code==503 and response.json()['code']=='SOURCE_EVIDENCE_MISSING'
    assert len(t.seen)==(0 if mode=='push' else 1) and not t.scripts
    with sqlite3.connect(t.database) as db:
        answer,success,artifact,trace=db.execute('SELECT answer,success,artifact_json,retrieval_trace_json FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()
    assert answer=='' and not success and json.loads(artifact)['error']['code']=='SOURCE_EVIDENCE_MISSING'
    if mode=='push':assert json.loads(trace)['reason']=='rust_context_has_no_verified_text'
    else:assert json.loads(trace)['grounding_retry']['sources']==0


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_catalog_discovery_is_paginated_scoped_and_not_evidence_or_an_embedding_call(native_turn,tmp_path):
    t=native_turn;datasets=[]
    for group in ('a','b'):
        folder=tmp_path/group;folder.mkdir()
        for i in range(2):(folder/f'Permit-{i}.txt').write_text(f'PRIVATE BODY {group}{i}. Power 17.35 kW.',encoding='utf-8')
        dataset=t.client.post('/api/rag/datasets',json={'name':group}).raise_for_status().json()['id'];datasets.append(dataset)
        job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
        wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    with sqlite3.connect(t.database) as db:
        doc,name=db.execute('SELECT id,file_name FROM documents WHERE dataset_id=? ORDER BY file_name LIMIT 1',[datasets[0]]).fetchone()
    def after_catalog(body):
        payloads=[json.loads(m['content']) for m in body['messages'] if m.get('role')=='tool']
        first,last=payloads[-2:]
        assert first['sources']==last['sources']==[] and first['result']['evidence_admissible'] is False
        assert first['result']['total']==4 and first['result']['next_offset']==2
        assert last['result']['next_offset'] is None
        assert len({d['id'] for p in (first,last) for d in p['result']['documents']})==4
        assert 'PRIVATE BODY' not in json.dumps(body)
        assert 'read_source' in [x['function']['name'] for x in body['tools']]
        return {'tool':'read_source','args':{'doc_id':doc}}
    t.scripts.extend([{'tool':'search_sources','args':{'q':'Permit','view':'documents','limit':2}},
                      {'tool':'search_sources','args':{'q':'Permit','view':'documents','offset':2,'limit':2}},
                      after_catalog,source_excerpt_reply])
    before=len(t.embeddings.calls)
    scope={'scope_type':'datasets','dataset_ids':datasets,'selected_sources_only':True}
    result=t.client.post('/api/chat',json={'question':'Read permit power','mode':'search','retrieval_mode':'pull','scope':scope}).raise_for_status().json()
    assert len(t.embeddings.calls)==before and result['retrieval_trace']['source_inspection']['performed'] is True
    assert result['source_map'][0]['doc_id']==doc
    def only_selected(body):
        result=json.loads(next(m['content'] for m in reversed(body['messages']) if m.get('role')=='tool'))
        assert result['result']['total']==1 and result['result']['documents'][0]['id']==doc
        return {'tool':'read_source','args':{'doc_id':doc}}
    t.scripts.extend([{'tool':'search_sources','args':{'q':'Permit','view':'documents'}},only_selected,{'text':'Read [Источник 1]'}])
    t.client.post('/api/chat',json={'question':'Read selected permit','mode':'search','retrieval_mode':'pull',
        'scope':scope,'target_files':[name]}).raise_for_status()
    t.scripts.extend([{'tool':'dataset_map','args':{'dataset_id':datasets[0]}},only_selected,{'text':'Read [Источник 1]'}])
    t.client.post('/api/chat',json={'question':'List and read only the selected permit','mode':'search','retrieval_mode':'pull',
        'scope':scope,'target_files':[name]}).raise_for_status()


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_ocr_provenance_survives_retrieval_and_warns_the_model(native_turn,tmp_path):
    from contextlib import closing
    from qdrant_client import QdrantClient,models
    from tests.test_light_native_intake_execution import settings
    t=native_turn;folder=tmp_path/'source';folder.mkdir()
    (folder/'proof.txt').write_text('OCR projection control 17.35 kW. '+('Controlled source text. '*10),encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'OCR provenance projection'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    # A controlled payload annotation tests projection only, not OCR accuracy.
    with closing(QdrantClient(url=t.env['LES_LIGHT_QDRANT_URL'],api_key=t.env['LES_LIGHT_QDRANT_API_KEY'],check_compatibility=False)) as client:
        client.set_payload(settings()['RAG_COLLECTION_NAME'],payload={'ocr':True,'visual_content':True,'unread_visual_count':1},points=models.Filter(must=[models.FieldCondition(key='dataset_id',match=models.MatchValue(value=dataset))]))
    t.scripts.append(source_excerpt_reply)
    result=t.client.post('/api/chat',json={'question':'OCR projection control?','mode':'search','retrieval_mode':'push',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert result['source_map'][0]['ocr'] is True
    assert 'Текст получен OCR' in json.dumps(t.seen[0]['messages'],ensure_ascii=False)
    assert result['source_map'][0]['visual_content'] is True
    assert 'Текстовая выдержка не подтверждает' in json.dumps(t.seen[0]['messages'],ensure_ascii=False)


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
@pytest.mark.parametrize('supplies_citation',[True,False])
def test_document_answer_gets_one_citation_revision_and_failure_is_saved(native_turn,tmp_path,supplies_citation):
    t=native_turn;folder=tmp_path/'source';folder.mkdir()
    (folder/'proof.txt').write_text('Controlled power 17.35 kW. '+('Verified original text. '*10),encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Citation format'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    # Isolate citation repair; numeric commits have their own stricter row contract.
    t.scripts.extend([{'text':'Verified value without a reference'},{'text':'Verified value [Источник 1]' if supplies_citation else 'Still no reference'}])
    response=t.client.post('/api/chat',json={'question':'Controlled power?','mode':'search','retrieval_mode':'push',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}})
    assert len(t.seen)==2 and all(not request.get('tools') for request in t.seen)
    assert 'citation_format_required' in json.dumps(t.seen[1]['messages'])
    if supplies_citation:
        result=response.raise_for_status().json()
        assert result['answer']=='Verified value [Источник 1]' and result['retrieval_trace']['citation_retry'] is True
    else:
        assert response.status_code>=400 and response.json()['code']=='SOURCE_CITATION_MISSING'
        with sqlite3.connect(t.database) as db:
            answer,success,artifact=db.execute('SELECT answer,success,artifact_json FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()
        assert answer=='' and not success and json.loads(artifact)['error']['code']=='SOURCE_CITATION_MISSING'


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_hybrid_keeps_four_documents_before_factual_answer(native_turn,tmp_path):
    t=native_turn;folder=tmp_path/'source';folder.mkdir()
    proofs=[f'Control source number {i}. '+('Common measurement data. '*10) for i in range(4)]
    for i,proof in enumerate(proofs):(folder/f'{i}.txt').write_text(proof,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Hybrid breadth'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    def answer(body):
        prompt=body['messages'][0]['content']
        assert 'На этом шаге выбирай инструменты' not in prompt
        assert 'Ответ без вызова допустим только на этапе ответа' not in prompt
        assert body.get('tools'), 'Optional refinement must remain available in Hybrid'
        return {'text':'Common measurement data. [Источник 1]'}
    t.scripts.append(answer)
    result=t.client.post('/api/chat',json={'question':'Common measurement data?','mode':'search','retrieval_mode':'hybrid',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    delivered=json.dumps(t.seen[0]['messages'])
    assert all(f'{i}.txt' in delivered for i in range(4))
    assert all(proof.rstrip() in delivered for proof in proofs)
    assert result['retrieval_trace']['contexts'][0]['folder_question'] is False
    assert result['retrieval_trace']['contexts'][0]['single_pass'] is True
    assert 'reader_budget_max_chars' not in delivered
    assert 'les.model-section-coverage.v1' not in delivered
    assert 'les.model-coverage-summary.v1' not in delivered
    assert 'citation_format_required' in delivered
    assert len(t.seen)==1 and result['artifact']['tool_results']==[]
    assert len(result['source_map'])==4
    assert result['retrieval_trace']['prefetch']['read_receipt']['schema']=='les.indexed-read.v1'
    assert result['retrieval_trace']['source_inspection']['performed'] is True


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_first_hybrid_window_grants_reader_budget_on_tool_call(native_turn, tmp_path):
    t = native_turn
    folder = tmp_path / 'reader-budget'
    folder.mkdir()
    proof = 'Ventilation control pressure is stable.'
    path = folder / 'note.txt'
    path.write_text(proof, encoding='utf-8')
    dataset = t.client.post('/api/rag/datasets', json={'name': 'Reader budget'}).raise_for_status().json()['id']
    job = t.client.post('/api/rag/index-external', json={
        'path': str(folder), 'dataset_id': dataset, 'background': True,
    }).raise_for_status().json()['intake_job_id']
    wait_for(lambda: t.client.get('/api/light/intake', params={'id': job}).json()['status'] == 'completed', timeout=40)

    read = source_read(t, dataset, path.name)
    read['args']['max_chars'] = 16000

    def answer(body):
        messages = body['messages']
        assert any(message['role'] == 'tool' for message in messages)
        result = json.loads(next(message['content'] for message in reversed(messages) if message['role'] == 'tool'))
        grant = result['result']['context_budget']
        assert grant['requested_max_chars'] == 16000
        assert 0 < grant['granted_max_chars'] < 16000
        evidence = '\n'.join(message.get('content') or '' for message in messages if message['role'] != 'tool')
        assert proof in evidence
        index = re.search(r'\[Источник (\d+)(?:\]| \|)', evidence)[1]
        return {'text': f'{proof} [Источник {index}]'}

    t.scripts.extend([read, answer])
    result = t.client.post('/api/chat', json={
        'question': 'Is the ventilation control pressure stable?',
        'mode': 'search', 'retrieval_mode': 'hybrid',
        'scope': {'scope_type': 'dataset', 'dataset_ids': [dataset]},
    }).raise_for_status().json()
    contexts = result['retrieval_trace']['contexts']
    assert [context['single_pass'] for context in contexts] == [True, False]
    assert proof in result['answer']
    assert result['retrieval_trace']['citation_syntax']['indexes']
    receipt, = result['artifact']['tool_results']
    assert receipt['result']['passages'][0]['text'] == proof


@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
@pytest.mark.parametrize('filtered,cites_checked_file', [(True, False), (True, True), (False, True)])
def test_hybrid_reports_no_match_in_a_read_without_aborting_the_chat(native_turn, tmp_path, filtered, cites_checked_file):
    t = native_turn
    folder = tmp_path / 'sensor-manual'
    folder.mkdir()
    path = folder / 'manual.txt'
    path.write_text('Calibration temperature for the sensor is 19 degrees.', encoding='utf-8')
    dataset = t.client.post('/api/rag/datasets', json={'name': 'Sensor manual'}).raise_for_status().json()['id']
    job = t.client.post('/api/rag/index-external', json={
        'path': str(folder), 'dataset_id': dataset, 'background': True,
    }).raise_for_status().json()['intake_job_id']
    wait_for(lambda: t.client.get('/api/light/intake', params={'id': job}).json()['status'] == 'completed', timeout=40)
    read = source_read(t, dataset, path.name)
    if filtered:
        read['args']['q'] = 'warranty'
    else:
        read['args'].pop('limit')
    missing = 'В прочитанных материалах папки срок гарантии не найден.'

    def answer(body):
        tool = next(message for message in body['messages'] if message['role'] == 'tool')
        payload = json.loads(tool['content'])
        assert payload['status'] == 'ok'
        if filtered:
            assert payload['result']['coverage'] == 'no_matches'
            assert payload['result']['reading_scope'] == 'query_matches'
            assert payload['result']['complete_corpus'] is False
            assert payload['result']['passages'] == []
            assert payload.get('sources', []) == []
            index = 1
        else:
            assert payload['result']['coverage'] == 'complete'
            assert payload['result']['read_sources'][0]['doc_id'] == read['args']['doc_id']
            index = payload['result']['read_sources'][0]['source_indexes'][0]
            delivered = '\n'.join(m.get('content') or '' for m in body['messages'] if m['role'] != 'tool')
            assert 'Calibration temperature for the sensor is 19 degrees.' in delivered
        citation = f' Проверен файл [Источник {index}].' if cites_checked_file else ''
        return {'text': f'[[NO_EVIDENCE]] {missing}{citation}'}

    t.scripts.extend([read, answer])
    reply = t.client.post('/api/chat', json={
        'question': 'What is the warranty period for the sensor?',
        'mode': 'search', 'retrieval_mode': 'hybrid',
        'scope': {'scope_type': 'dataset', 'dataset_ids': [dataset]},
    })
    assert reply.status_code == 200, reply.text
    result = reply.json()
    expected = 'В просмотренных материалах не удалось найти ответ на этот вопрос.' if cites_checked_file else missing
    assert result['answer'] == expected
    assert result['retrieval_trace']['citation_syntax']['indexes'] == []
    assert result['artifact']['completion_status'] == 'completed'
    assert len(t.seen) == 2


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_pull_recovers_one_ungrounded_completion_by_reading_the_selected_dataset(native_turn,tmp_path):
    t=native_turn
    folder=tmp_path/'source';folder.mkdir()
    proof='Controlled measurement 17.35 kW. '+('Source evidence retained. '*10)
    (folder/'source.txt').write_text(proof,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Grounding recovery'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    t.scripts.extend([{'text':'UNGROUNDED DRAFT MUST BE DISCARDED'},source_excerpt_reply])
    response=t.client.post('/api/chat',json={'question':'Controlled measurement?','retrieval_mode':'pull','mode':'search',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert len(t.seen)==2 and response['artifact']['tool_results']==[]
    assert proof not in json.dumps(t.seen[0]['messages'])
    assert proof.rstrip() in json.dumps(t.seen[1]['messages'])
    assert response['artifact']['validation']=='source_rows_verified' and proof.rstrip() in response['source_map'][0]['quote']
    assert response['source_map'][0]['dataset_id']==dataset
    assert response['retrieval_trace']['grounding_retry'] is True
    with sqlite3.connect(t.database) as db:
        saved=db.execute('SELECT answer FROM chat_history ORDER BY id DESC LIMIT 1').fetchone()[0]
    assert saved==response['answer'] and 'UNGROUNDED' not in saved


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_due_watch_is_serviced_before_another_datasets_bulk_import_finishes(native_turn, tmp_path):
    t=native_turn
    folder=tmp_path/'watched';folder.mkdir()
    source=folder/'record.txt';source.write_text('Original controlled observation. '*25,encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Watched'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True,'watch':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    watch=t.client.get('/api/light/folder-watches').raise_for_status().json()['watches'][0]
    t.client.post('/api/light/folder-watches',json={'id':watch['id'],'enabled':False}).raise_for_status()
    bulk=tmp_path/'bulk';bulk.mkdir()
    for number in range(20):
        (bulk/f'{number:02}.txt').write_text(f'BULK-{number} '+('Background source data. '*70),encoding='utf-8')
    other=t.client.post('/api/rag/datasets',json={'name':'Bulk'}).raise_for_status().json()['id']
    t.embeddings.on_request=lambda _:time.sleep(.05)
    queued=t.client.post('/api/rag/index-external',json={'path':str(bulk),'dataset_id':other,'background':True,'parse_limit':1}).raise_for_status().json()['intake_job_id']
    source.write_text('Changed controlled observation. '*25,encoding='utf-8')
    expected=hashlib.sha256(source.read_bytes()).hexdigest()
    t.client.post('/api/light/folder-watches',json={'id':watch['id'],'enabled':True}).raise_for_status()
    def caught_up():
        with sqlite3.connect(t.database) as db:
            return db.execute('SELECT file_hash FROM documents WHERE dataset_id=?',(dataset,)).fetchone()[0]==expected
    wait_for(caught_up,timeout=30)
    assert t.client.get('/api/light/intake',params={'id':queued}).json()['status']!='completed'
    t.embeddings.on_request=None


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_ranked_fragment_survives_parent_expansion_with_a_small_evidence_budget(native_turn, tmp_path):
    t = native_turn
    folder = tmp_path/'source'
    folder.mkdir()
    marker = 'CONTROL_MARKER_1735'
    paragraphs = [('Unrelated paragraph '+str(i)+'. ')*25 for i in range(3)]
    paragraphs.append(marker+' '+('The matching detail stays with its source. '*14))
    (folder/'sections.txt').write_text('\n\n'.join(paragraphs),encoding='utf-8')
    dataset=t.client.post('/api/rag/datasets',json={'name':'Parent budget'}).raise_for_status().json()['id']
    job=t.client.post('/api/rag/index-external',json={'path':str(folder),'dataset_id':dataset,'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda:t.client.get('/api/light/intake',params={'id':job}).json().get('status')=='completed',timeout=40)
    read=source_read(t,dataset,'sections.txt');read['args'].update(q=marker,max_chars=900)
    t.scripts.extend([{'tool':'search_sources','args':{'q':marker,'limit':1,'max_chars':900}},read,
                      {'text':'Confirmed source [Источник 1]'}])
    response=t.client.post('/api/chat',json={'question':'Read the exact control marker','mode':'search',
        'retrieval_mode':'pull',
        'scope':{'scope_type':'dataset','dataset_ids':[dataset],'selected_sources_only':True}}).raise_for_status().json()
    assert marker in json.dumps(t.seen[-1]['messages'])
    assert response['source_map'][0]['doc_name'].endswith('sections.txt')


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_push_pull_and_hybrid_share_retrieval_and_keep_plain_chat_unscoped(native_turn, tmp_path):
    t = native_turn
    proof = 'Номинальная мощность контрольной установки составляет 17,35 кВт.'
    folder = tmp_path / 'Источники с пробелами'
    folder.mkdir()
    (folder/'Параметры.txt').write_text(proof, encoding='utf-8')
    (folder/'Архив.txt').write_text('Архивная запись о резервном отделе и квартальном обзоре проходов.', encoding='utf-8')
    dataset = t.client.post('/api/rag/datasets', json={'name':'Нормативы'}).raise_for_status().json()['id']
    job = t.client.post('/api/rag/index-external', json={'path':str(folder),'dataset_id':dataset,
                       'background':True}).raise_for_status().json()['intake_job_id']
    wait_for(lambda: t.client.get('/api/light/intake', params={'id':job}).json().get('status') == 'completed', timeout=40)

    def tools(supported):
        stamp = datetime.now(timezone.utc)
        names = [CapabilityName.CHAT_COMPLETIONS, CapabilityName.STREAMING]
        if supported:
            names.append(CapabilityName.TOOLS)
        t.registry.save_capability_snapshot(CapabilitySnapshot(
            f'cap:mode-{supported}', t.revision.revision_id,
            tuple(CapabilityObservation(name,CapabilityState.SUPPORTED,'probe',stamp) for name in names),
            stamp, datetime(2099,1,1,tzinfo=timezone.utc), {'observed_context_tokens':'24000'},
        ), actor='admin:test')

    question = 'Какая мощность у контрольной установки?'
    scope = {'scope_type':'dataset','dataset_ids':[dataset],'project_ids':[],'selected_sources_only':True}
    base = {'question':question,'scope':scope,'mode':'search'}
    answer = source_excerpt_reply

    def ask(mode, script, **overrides):
        t.seen.clear()
        t.scripts.extend(script)
        return t.client.post('/api/chat', json={**base,'retrieval_mode':mode,**overrides})

    def delivered(body):
        for message in body['messages']:
            text = message.get('content') or ''
            if proof in text and ('[Фрагмент S' in text or
                    re.search(r'(?m)^\[Источник \d+ \| [^\]\n]+\]\n'+re.escape(proof),text)):
                return True
        return False

    def check_result(result, mode):
        assert result['retrieval_trace']['mode'] == mode
        assert '17.35' in result['answer'].replace(',', '.')
        assert result['source_map'][0]['dataset_id'] == dataset
        assert result['source_map'][0]['doc_name'].endswith('Параметры.txt')
        assert result['source_map'][0]['url'].startswith('/api/')
        return result['source_map'][0]['qdrant_point_id']

    tools(False)
    before = len(t.embeddings.calls)
    pushed = ask('push', [answer]).raise_for_status().json()
    assert len(t.seen) == 1 and delivered(t.seen[0])
    assert not t.seen[0].get('tools')
    assert pushed['retrieval_trace']['prefetch']['candidates'] >= 1
    assert pushed['artifact']['tool_results'] == []
    point = check_result(pushed, 'push')
    assert len(t.embeddings.calls) == before + 1

    tools(True)
    call = {'tool':'search_sources','args':{'q':question}}
    read=source_read(t,dataset,'Параметры.txt')
    pulled = ask('pull', [call, read, answer]).raise_for_status().json()
    assert not delivered(t.seen[0]) and delivered(t.seen[-1])
    assert delivered(t.seen[1])
    assert pulled['retrieval_trace']['prefetch'] is None
    assert check_result(pulled, 'pull') == point

    hybrid = ask('hybrid', [call, read, answer]).raise_for_status().json()
    assert all(delivered(b) for b in t.seen)
    assert any(tool['function']['name']=='search_sources' for tool in t.seen[0]['tools'])
    assert hybrid['artifact']['tool_results'][0]['tool'] == 'search_sources'
    assert check_result(hybrid, 'hybrid') == point

    before = len(t.embeddings.calls)
    plain = ask('push', [{'text':'Обычный разговор'}], scope={'scope_type':'none'}).raise_for_status().json()
    assert plain['retrieval_trace']['mode'] == 'none' and plain['source_map'] == []
    assert not delivered(t.seen[0])
    assert len(t.embeddings.calls) == before
    invalid = ask('typo', [])
    assert invalid.status_code == 422 and invalid.json()['code'] == 'CHAT_RETRIEVAL_MODE_INVALID'
    assert t.seen == []

    if model := os.getenv('LES_TEST_LOCAL_RAG_MODEL'):
        revision = t.registry.create_connection(
            display_name='Local acceptance model', base_url='http://127.0.0.1:11434',
            model_id=model, locality=ConnectionLocality.LOOPBACK, requested_context_tokens=8192,
            secret_ref=None, extension_type=None, actor='admin:test',
        )
        stamp = datetime.now(timezone.utc)
        t.registry.save_capability_snapshot(CapabilitySnapshot(
            'cap:local-rag', revision.revision_id,
            (CapabilityObservation(CapabilityName.CHAT_COMPLETIONS,CapabilityState.SUPPORTED,'probe',stamp),),
            stamp, datetime(2099,1,1,tzinfo=timezone.utc),
            {'observed_context_tokens':'8192','chat_protocol':'native_chat_v1'},
        ), actor='admin:test')
        binding = t.registry.get_role_binding(ConnectionRole.ANSWER)
        t.registry.bind_role(ConnectionRole.ANSWER, revision.revision_id,
                             expected_binding_revision=binding.binding_revision, actor='admin:test')
        result = t.client.post('/api/chat', json={**base,'retrieval_mode':'push',
                               'question':'Какова номинальная мощность контрольной установки? Назови число и единицу.',
                               'response_length':'short'}, timeout=150).raise_for_status().json()
        assert check_result(result, 'push') == point


def test_word_original_reader_preserves_rows_and_cursor_without_index_or_model(native_turn):
    from docx import Document
    from tests.test_light_native_chat_turn import source_pdf
    t=native_turn
    parser=os.getenv('LES_TEST_NATIVE_DOCUMENT_PARSERS')
    if parser:
        t.env['LES_NATIVE_DOCUMENT_PARSERS']=parser
        t.children[-1].terminate();t.children[-1].wait(timeout=10)
        t.start()
    source_pdf(t)
    original=t.state/'Таблица 日本語.docx'
    word=Document();word.add_heading('Нагрузки оборудования',level=1)
    table=word.add_table(rows=1,cols=3)
    for cell,text in zip(table.rows[0].cells,['Позиция','Мощность, кВт','Количество']):cell.text=text
    for i in range(500):
        for cell,text in zip(table.add_row().cells,[f'Насос {i}',f'{i}.25',str(i+1)]):cell.text=text
    word.save(original);digest=hashlib.sha256(original.read_bytes()).hexdigest()
    with sqlite3.connect(t.database) as db:
        db.execute('UPDATE documents SET file_name=?,source_path=?,file_hash=?',('folder/Таблица.docx',str(original),digest))
    args={'doc_id':'registered-document','source_sha256':digest,'max_chars':12000,'limit':16}
    bodies=[];units=[];view=None;end=0;calls=0
    while True:
        response=t.client.post('/api/rag/sources/call',json={'tool':'read_source','args':args})
        response.raise_for_status();value=response.json()['result'];view=view or value['view_sha256']
        if parser:assert value['extractor']=='les.docling-word.parts.v1'
        assert value['view_sha256']==view
        for passage in value['passages']:
            source=passage['source'];assert source['start_byte']==end
            body=passage['text'][passage['context_prefix_chars']:]
            assert hashlib.sha256(body.encode()).hexdigest()==passage['body_sha256']
            end=source['end_byte'];units.append(source['ordinal']);bodies.append(body)
        calls+=1
        if value['next_offset'] is None:break
        assert value['next_offset']==value['offset']+len(value['passages'])
        args.update(offset=value['next_offset'],view_sha256=view)
        assert calls<50
    assert units==list(range(len(units))) and calls>1
    full=''.join(bodies)
    rows=[[cell.strip() for cell in line.split('|')[1:-1]] for line in full.splitlines() if line.startswith('|')]
    for i in range(500):
        assert rows.count([f'Насос {i}',f'{i}.25',str(i+1)])==1
    stale=t.client.post('/api/rag/sources/call',json={'tool':'read_source','args':{**args,'offset':1,'view_sha256':'0'*64}})
    assert stale.status_code==409 and stale.json()['code']=='SOURCE_VIEW_CHANGED'
    original.write_bytes(original.read_bytes()+b'changed')
    stale=t.client.post('/api/rag/sources/call',json={'tool':'read_source','args':args})
    assert stale.status_code==409 and stale.json()['code']=='SOURCE_REVISION_CHANGED'
    assert not t.seen, 'Reading an original must not request the answer model'


def test_word_filtered_compound_match_is_not_reported_as_a_complete_document(native_turn):
    from docx import Document
    from tests.test_light_native_chat_turn import source_pdf
    t = native_turn
    source_pdf(t)
    original = t.state / 'compound.docx'
    word = Document()
    word.add_heading('Equipment', level=1)
    for i in range(20):
        word.add_paragraph(f'Independent background section {i}. ' + 'Technical conditions. ' * 30)
    table = word.add_table(rows=1, cols=3)
    for cell, text in zip(table.rows[0].cells, ['Item', 'Description', 'Quantity']):
        cell.text = text
    for cell, text in zip(table.add_row().cells, ['A-1', 'Модуль SpeedDome-камерами', '17.25']):
        cell.text = text
    word.save(original)
    digest = hashlib.sha256(original.read_bytes()).hexdigest()
    with sqlite3.connect(t.database) as db:
        db.execute('UPDATE documents SET file_name=?,source_path=?,file_hash=?',
                   ('compound.docx', str(original), digest))
    args = {'doc_id': 'registered-document', 'source_sha256': digest,
            'q': 'камера', 'max_chars': 12000, 'limit': 16}
    value = t.client.post('/api/rag/sources/call', json={'tool': 'read_source', 'args': args}).raise_for_status().json()['result']
    assert any('17.25' in p['text'] and 'SpeedDome-камерами' in p['text'] for p in value['passages'])
    assert value['document_fragments'] > value['total_fragments']
    assert value['reading_scope'] == 'query_matches'
    assert value['coverage'] == 'bounded' and value['matches_exhausted'] is True
    assert value['next_offset'] is None
    wrong_number = t.client.post('/api/rag/sources/call', json={
        'tool': 'read_source', 'args': {**args, 'q': '117.25'}})
    assert wrong_number.json()['code'] == 'SOURCE_SECTION_NOT_FOUND'
    assert not t.seen, 'The shared source reader must not call an answer model'


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
@pytest.mark.parametrize('expired', [False, True])
def test_indexed_turn_keeps_source_cards_without_reopening_pdf_or_requiring_labels(native_turn, tmp_path, expired):
    t = native_turn
    if expired:
        with sqlite3.connect(t.database) as database:
            updated = database.execute(
                'UPDATE les_model_capability_snapshots SET observed_at=?, expires_at=? WHERE connection_revision_id=?',
                ('2000-01-01T00:00:00+00:00', '2000-01-02T00:00:00+00:00', t.revision.revision_id),
            )
            assert updated.rowcount == 1
    effective = t.client.get('/api/model-connections/effective').raise_for_status().json()['roles']['answer']
    assert effective['revision_id'] == t.revision.revision_id and effective.get('status') != 'blocked'
    folder = tmp_path / 'indexed-documents'
    folder.mkdir()
    path = write_pdf(folder / 'Pressure.pdf', [b'BT /F1 12 Tf 50 700 Td (Control pressure 17.35 kPa) Tj ET'])
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    dataset = t.client.post('/api/rag/datasets', json={'name': 'Indexed pressure'}).raise_for_status().json()['id']
    job = t.client.post('/api/rag/index-external', json={
        'path': str(folder), 'dataset_id': dataset, 'background': True,
    }).raise_for_status().json()['intake_job_id']
    wait_for(lambda: t.client.get('/api/light/intake', params={'id': job}).json().get('status') == 'completed', timeout=40)

    def answer(body):
        assert not body.get('tools')
        assert any('Control pressure 17.35 kPa' in message['content'] for message in body['messages'])
        return {'text': '17.35 kPa [Источник 99999]'}

    backup = path.with_suffix('.offline')
    path.rename(backup)
    t.scripts.append(answer)
    try:
        result = t.client.post('/api/chat', json={
            'question': 'What is the control pressure?', 'mode': 'search', 'retrieval_mode': 'indexed',
            'scope': {'scope_type': 'dataset', 'dataset_ids': [dataset], 'selected_sources_only': True},
        }).raise_for_status().json()
    finally:
        backup.rename(path)
    assert len(t.seen) == 1
    assert '17.35 kPa' in result['answer']
    assert result['retrieval_trace']['citation_check']['unresolved'] == [99999]
    source = result['source_map'][0]
    assert source['page'] == 1 and source['url'].endswith('#page=1')
    assert source['source_sha256'] == digest and source['evidence_kind'] == 'indexed_chunk'
    assert 'Control pressure 17.35 kPa' in source['quote']
    raw = t.client.get(source['url'].split('#')[0]).raise_for_status().content
    assert hashlib.sha256(raw).hexdigest() == digest


@pytest.mark.parametrize('native_turn', ['rag'], indirect=True)
def test_indexed_chat_keeps_both_exact_workbook_copies_and_excludes_similar_names(native_turn, tmp_path):
    from openpyxl import Workbook

    turn = native_turn
    folder = tmp_path / 'workbooks'
    question = 'Сравни первые строки двух книг РТ1.xlsx в приложениях Г и Д проекта СЗЗ.'
    for appendix, filename, value in (
        ('Г', 'РТ1.xlsx', 'GROUND_TRUTH_G 83.4'),
        ('Д', 'РТ1.xlsx', 'GROUND_TRUTH_D 72.3'),
        ('Д', 'РТ11.xlsx', 'WRONG_BOOK 19.2'),
    ):
        path = folder / 'Проект СЗЗ' / f'Приложение {appendix}' / filename
        path.parent.mkdir(parents=True, exist_ok=True)
        book = Workbook()
        sheet = book.active
        sheet.title = 'Расчет'
        sheet.append(['Расчёт проекта СЗЗ', 'Первый источник шума'])
        sheet.append(['Дневное значение на 1000 Гц', value])
        sheet.append(['Ночное значение на 1000 Гц', 0])
        if filename == 'РТ11.xlsx':
            sheet.append([question, value])
        book.save(path)
        book.close()

    dataset = turn.client.post('/api/rag/datasets', json={'name': 'Named workbooks'}).raise_for_status().json()['id']
    job = turn.client.post('/api/rag/index-external', json={
        'path': str(folder), 'dataset_id': dataset, 'background': True,
    }).raise_for_status().json()['intake_job_id']
    wait_for(lambda: turn.client.get('/api/light/intake', params={'id': job}).json().get('status') == 'completed', timeout=50)
    generic = turn.client.post('/api/rag/sources/call', json={
        'tool': 'search_sources', 'args': {'q': question, 'dataset_id': dataset, 'limit': 12},
    }).raise_for_status().json()
    assert any(source['doc_name'].endswith('/РТ11.xlsx') for source in generic['sources'])

    turn.scripts.append({'text': 'Получены строки обеих книг.'})
    result = turn.client.post('/api/chat', json={
        'question': question, 'mode': 'search', 'retrieval_mode': 'indexed',
        'scope': {'scope_type': 'dataset', 'dataset_ids': [dataset], 'selected_sources_only': False},
    }).raise_for_status().json()
    assert len(turn.seen) == 1
    transferred = '\n'.join(message['content'] for message in turn.seen[0]['messages'])
    assert 'GROUND_TRUTH_G 83.4' in transferred and 'GROUND_TRUTH_D 72.3' in transferred
    assert 'WRONG_BOOK' not in transferred and 'РТ11.xlsx' not in transferred
    workbooks = result['source_map']
    assert {source['doc_name'].split('/')[-2] for source in workbooks} == {'Приложение Г', 'Приложение Д'}
    assert all(source['doc_name'].endswith('/РТ1.xlsx') for source in workbooks)
