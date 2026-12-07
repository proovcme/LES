"""Run paired Forest/Qdrant retrieval on a frozen synthetic corpus."""
from datetime import datetime, timezone
from pathlib import Path
import json
import os
import shutil
import subprocess
import httpx
import pytest
from proxy.services.model_connection_contracts import (
    CapabilityName, CapabilityObservation, CapabilitySnapshot,
    CapabilityState, ConnectionLocality, ConnectionRole,
)
from tests.test_light_native_api import free_port, wait_for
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

@pytest.mark.parametrize('native_turn', ['rag-small'], indirect=True)
def test_small_corpus(native_turn, tmp_path):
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
    finally:
        ollama.terminate()
        ollama.wait(timeout=15)
        log.close()
