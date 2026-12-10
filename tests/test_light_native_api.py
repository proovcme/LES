"""HTTP acceptance against the real native Windows API and SQLite."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import time
from urllib.parse import quote

import httpx
import pytest

MODEL_BRIDGE_TOKEN = '1' * 64


def free_port():
    with socket.socket() as handle:
        handle.bind(('127.0.0.1',0))
        return handle.getsockname()[1]


def wait_for(action,timeout=10):
    end=time.monotonic()+timeout
    while time.monotonic()<end:
        try:
            value=action()
            if value:return value
        except (OSError,httpx.HTTPError):
            pass
        time.sleep(.03)
    raise AssertionError('Isolated native API deadline')


def static_frontend(folder):
    frontend = folder/'Интерфейс с пробелами'
    (frontend/'assets').mkdir(parents=True)
    files = {
        'index.html': '<html lang="ru"><title>Лес 🌲</title></html>',
        'assets/main.js': 'console.log("Лес 🌲");',
        'assets/main.css': 'body { color: green; }',
        'assets/Файл с пробелами.svg': '<svg xmlns="http://www.w3.org/2000/svg"/>',
    }
    for name, content in files.items():
        (frontend/name).write_bytes(content.encode('utf-8'))
    (frontend/'build-receipt.json').write_text(json.dumps({
        'schema':'les.frontend.v1',
        'files': {name:hashlib.sha256(content.encode('utf-8')).hexdigest() for name, content in files.items()},
    }), encoding='utf-8')
    (frontend/'private.txt').write_text('unlisted fixture')
    return frontend


def native_trust(folder, role=None):
    (folder/'state/.env').write_text('TRUSTED_NETWORKS=' + ('127.0.0.1/32' if role else '')
                                   + '\nTRUSTED_NETWORK_ROLE=' + (role or 'admin') + '\n', encoding='utf-8')


@pytest.fixture
def gateway(tmp_path):
    executable=os.getenv('LES_TEST_NATIVE_API')
    if not executable:
        pytest.skip('Build les-api and set LES_TEST_NATIVE_API for its HTTP/streaming gate')
    native_port=free_port()
    log=(tmp_path/'servers.log').open('wb')
    children=[]
    try:
        (tmp_path/'state/data').mkdir(parents=True)
        native_trust(tmp_path)
        with sqlite3.connect(tmp_path/'state/data/les_meta.db') as db:
            db.execute('CREATE TABLE auth_keys(key_value TEXT PRIMARY KEY,role TEXT,expires_at TEXT,is_active INTEGER)')
            db.executemany('INSERT INTO auth_keys VALUES(?,?,?,?)',[
                ('approved-fixture','admin',None,1),('user-fixture','user',None,1)])
        database=tmp_path/'Диалоги 日本語.sqlite'
        frontend=static_frontend(tmp_path)
        children.append(subprocess.Popen([executable,'--listen',f'127.0.0.1:{native_port}',
            '--database',str(database),'--state',str(tmp_path/'state'),
            '--frontend-assets',str(frontend)],cwd=tmp_path,stdout=log,stderr=subprocess.STDOUT,
            env={**os.environ,'LES_INTERNAL_MODEL_TOKEN':MODEL_BRIDGE_TOKEN,
                 'LES_ENV_PATH':str(tmp_path/'state/.env'),'LES_LIGHT_INSTANCE_ID':'fixture'},
            creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0)))
        url=f'http://127.0.0.1:{native_port}'
        with httpx.Client(base_url=url,timeout=15,trust_env=False,headers={'X-API-Key':'approved-fixture'}) as client:
            wait_for(lambda:client.get('/api/light/instance').status_code==200)
            yield client,database,tmp_path
    finally:
        for child in reversed(children):
            if child.poll() is None:child.kill()
            child.wait(timeout=5)
        log.close()


def test_private_model_bridge_rejects_browser_and_out_of_scope_targets(gateway):
    client, _, _ = gateway
    path = '/api/light/internal-model-http'
    target = 'http://127.0.0.1:11434/api/chat'
    token = {'X-Les-Model-Token': MODEL_BRIDGE_TOKEN}
    assert client.post(path, headers={'X-Les-Model-Target': target}, json={}).status_code == 404
    assert client.post(path, headers={**token, 'Origin': str(client.base_url).rstrip('/'),
                                      'X-Les-Model-Target': target}, json={}).status_code == 404
    for target in (
        'http://192.0.2.1:11434/api/chat', 'https://127.0.0.1:11434/api/chat',
        'http://127.0.0.1:11434/api/tags', 'http://user@127.0.0.1:11434/api/chat',
        'http://127.0.0.1:11434/api/chat?redirect=1', 'http://127.1:11434/api/chat',
        str(client.base_url.join('/api/chat')),
    ):
        response = client.post(path, headers={**token, 'X-Les-Model-Target': target}, json={})
        assert response.status_code == 400
        assert response.headers['x-les-model-bridge-error'] == 'MODEL_BRIDGE_TARGET_REJECTED'


def test_rejected_model_posts_deliver_errors_and_leave_the_api_usable(gateway):
    client, _, _ = gateway
    path='/api/light/internal-model-http'
    for i in range(64):
        denied=client.post(path,headers={'Origin':str(client.base_url).rstrip('/'),
            'X-Les-Model-Token':MODEL_BRIDGE_TOKEN,'X-Les-Model-Target':'http://127.0.0.1:11434/api/chat'},
            json={'untrusted':'Данные 日本語 '+str(i)})
        assert denied.status_code==404 and denied.json()['detail']=='Not Found'
        invalid=client.post(path,headers={'X-Les-Model-Token':MODEL_BRIDGE_TOKEN,
            'X-Les-Model-Target':'http://192.0.2.1:11434/api/chat'},json={'untrusted':str(i)})
        assert invalid.status_code==400
        assert invalid.headers['x-les-model-bridge-error']=='MODEL_BRIDGE_TARGET_REJECTED'
    assert client.get('/api/workspace/sessions').status_code==200


def test_auth_origin_and_native_route_ownership(gateway):
    client,database,_=gateway
    with httpx.Client(base_url=client.base_url,trust_env=False) as anonymous:
        response=anonymous.post('/api/workspace/sessions',json={'title':'must not write'})
        assert response.status_code==401 and not database.exists()
    response=client.post('/api/workspace/sessions',json={'title':'Лес 🌲'})
    assert response.status_code==200 and response.headers['x-les-handler']=='rust.workspace'
    sid=response.json()['session_id']
    assert client.get(f'/api/workspace/sessions/{sid}').json()['title']=='Лес 🌲'
    instance = client.get('/api/light/instance').raise_for_status()
    assert instance.headers['x-les-handler'] == 'rust.launcher'
    assert instance.json() == {'instance_id': 'fixture'}
    assert client.get('/api/workspace/sessions',headers={'Origin':'https://evil.invalid'}).status_code==403
    assert client.get('/api/workspace/sessions',headers={'Host':'evil.invalid'}).status_code==403


def test_native_shell_assets_and_classic_bookmarks(gateway):
    client, _, _ = gateway

    configuration = client.get('/api/light/frontend')
    assert configuration.headers['x-les-handler'] == 'rust.frontend'
    assert configuration.json() == {'legacy_url':None,'indexed_attachments':False,'native_model_settings':True,'native_mail':True}
    redirect = client.get('/app?session=сессия', follow_redirects=False)
    assert redirect.status_code == 307
    assert redirect.headers['location'] == '/app/?session=%D1%81%D0%B5%D1%81%D1%81%D0%B8%D1%8F'
    page = client.get(redirect.headers['location'])
    assert page.status_code == 200 and 'Лес 🌲' in page.text
    assert page.headers['x-les-handler'] == 'rust.frontend'
    csp = page.headers['content-security-policy']
    assert "script-src 'self'" in csp and "connect-src 'self'" in csp
    assert 'unsafe-inline' not in csp and 'unsafe-eval' not in csp
    assert page.headers['cache-control'] == 'no-store'
    js = client.get('/app/assets/main.js')
    assert js.headers['content-type'].startswith('text/javascript')
    assert 'Лес 🌲' in js.text
    assert client.get('/app/assets/main.css').headers['content-type'].startswith('text/css')
    assert client.get('/app/assets/Файл с пробелами.svg').headers['content-type'] == 'image/svg+xml'
    head = client.head('/app/assets/main.js')
    assert head.status_code == 200 and not head.content
    assert int(head.headers['content-length']) == len(js.content)
    assert client.get('/app/assets/main.js', headers={'If-None-Match':js.headers['etag']}).status_code == 304
    assert client.get('/app/private.txt').status_code == 404
    assert client.get('/app/%2e%2e/private.txt').status_code == 404
    assert client.get('/app/assets%5Cmain.js').status_code == 404
    assert client.post('/app/assets/main.js').status_code == 405
    assert client.get('/app/', headers={'Origin':'https://evil.invalid'}).status_code == 403
    forest = client.get('/qdrant-visualizer/index.html')
    assert forest.headers['x-les-handler'] == 'rust.frontend'
    assert 'data-native-forest="true"' in forest.text
    assert 'navigation.js' in forest.text
    navigation = client.get('/qdrant-visualizer/navigation.js').raise_for_status()
    assert navigation.headers['x-les-handler'] == 'rust.frontend'
    assert navigation.content == Path('qdrant_visualizer/navigation.js').read_bytes()
    assert client.head('/qdrant-visualizer/forest-scene.js').status_code == 200
    assert client.get('/qdrant-visualizer/private.txt').status_code == 404
    assert client.get('/classic?tab=chat').headers['location'] == '/app/'
    assert client.get('/classic?tab=data').headers['location'] == '/app/?panel=data'


def test_native_library_visibility_pagination_and_create_permissions(gateway):
    client, database, root_path = gateway
    with sqlite3.connect(database) as conn:
        conn.executescript("""
        CREATE TABLE datasets(id TEXT PRIMARY KEY,name TEXT,status TEXT,dataset_scope TEXT,module_id TEXT,chunk_count INT DEFAULT 0);
        CREATE TABLE documents(id TEXT PRIMARY KEY,dataset_id TEXT,file_name TEXT,status TEXT,file_size INT,chunk_count INT);
        INSERT INTO datasets VALUES('fixture','Проект 日本語','IDLE','user','',7),('hidden','Private','IDLE','system','',90);
        INSERT INTO documents VALUES('public','fixture','Раздел/ВЕДОМОСТЬ #?.xlsx','INDEXED',321,7),
          ('temporary','fixture','Раздел/~$owner.xlsx','PENDING',123,0),('secret','hidden','private.pdf','INDEXED',123,90);
        """)
    root = '/api/light/library'
    read = client.get(root)
    assert read.headers['x-les-handler'] == 'rust.library'
    assert [row['id'] for row in read.json()['datasets']] == ['fixture']
    assert read.json()['datasets'][0]['document_count'] == 1
    documents = client.get(root, params={'dataset_id':'fixture', 'q':'ведомость #?', 'limit':1}).json()
    assert documents['total'] == 1 and documents['documents'][0]['file_size'] == 321
    assert 'source_path' not in documents['documents'][0]
    identities = root + '/file-identities'
    query = {'dataset_id':'fixture'}
    assert client.get(identities, params=query, headers={'X-API-Key':'user-fixture'}).status_code == 403
    assert 'source_path' not in client.get(identities, params=query).raise_for_status().json()['documents'][0]
    with sqlite3.connect(database) as conn:
        conn.execute('ALTER TABLE documents ADD COLUMN source_path TEXT')
        conn.execute("UPDATE documents SET source_path='fixture/report.xlsx' WHERE id='public'")
    public_row = client.get(root, params={**query,'include_identity':'true'}).raise_for_status().json()['documents'][0]
    assert 'source_path' not in public_row
    binding = client.get(identities, params=query).raise_for_status().json()['documents'][0]
    assert binding['source_path'] == 'fixture/report.xlsx' and 'file_hash' not in binding
    assert client.get(root, params={'dataset_id':'fixture','offset':1}).json()['documents'] == []
    assert client.get(root, params={'dataset_id':'hidden'}).status_code == 404
    assert {n['id'] for n in client.get('/api/light/forest').json()['nodes']} == {
        'ds:fixture','fixture:Раздел/ВЕДОМОСТЬ #?.xlsx',
    }
    assert client.post('/api/rag/datasets', json={'name':'should fail'}, headers={'X-API-Key':'user-fixture'}).status_code == 403
    assert client.post('/api/rag/datasets', json={'name':'  '}).status_code == 400
    saved = client.post('/api/rag/datasets', json={'name':' Сборка 🌲 '}).raise_for_status().json()
    assert saved['name'] == 'Сборка 🌲'
    from uuid import UUID
    assert UUID(saved['id']).version == 4
    assert client.get(root, params={'dataset_id':saved['id']}).json()['total'] == 0
    jobs = root_path/'state/data/les_meta.db'
    jobs.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(jobs) as conn:
        conn.executescript("""
        CREATE TABLE jobs(id TEXT,type TEXT,status TEXT,dataset_id TEXT,processed INT,total INT,message TEXT);
        INSERT INTO jobs VALUES('current','dataset_intake','running','fixture',3,9,'absolute source path'),
          ('hidden','dataset_intake','running','hidden',5,9,'secret'),
          ('wrong-type','other','running','fixture',4,9,'secret');
        """)
    job = client.get('/api/light/intake?id=current').raise_for_status().json()
    assert job['processed'] == 3 and job['total'] == 9 and 'message' not in job
    assert client.get('/api/light/intake?id=hidden').status_code == 404
    assert client.get('/api/light/intake?id=wrong-type').status_code == 404


def test_corrupt_frontend_receipt_fails_closed(tmp_path):
    executable = os.getenv('LES_TEST_NATIVE_API')
    if not executable:
        pytest.skip('Build les-api to verify asset integrity')
    frontend = static_frontend(tmp_path)
    (frontend/'assets/main.js').write_text('changed after build')
    listen = free_port()
    process = subprocess.run([executable, '--listen', f'127.0.0.1:{listen}',
        '--database', str(tmp_path/'workspace.sqlite'),
        '--state', str(tmp_path/'state'), '--frontend-assets', str(frontend)],
        cwd=tmp_path, capture_output=True, timeout=10)
    assert process.returncode == 1 and b'FRONTEND_ASSET_INVALID' in process.stderr
    assert not (tmp_path/'workspace.sqlite').exists()


@pytest.mark.parametrize('trusted_role', [None, 'admin'])
def test_native_auth_policy_and_key_revocation(gateway, trusted_role):
    client, database, folder = gateway
    native_trust(folder, trusted_role)
    registry = folder/'state/data/les_meta.db'
    registry.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(registry) as db:
        db.execute('DROP TABLE auth_keys')
        db.execute('CREATE TABLE auth_keys (key_value TEXT PRIMARY KEY, role TEXT, expires_at TEXT, is_active INTEGER)')
        db.executemany('INSERT INTO auth_keys VALUES (?,?,?,?)', [
            ('approved-fixture', 'admin', '2099-01-01 12:00:00', 1),
            ('user-fixture', 'user', '2099-01-01T12:00:00.123456', 1),
            ('expired-fixture', 'user', '2001-01-01T00:00:00', 1),
            ('disabled-fixture', 'user', None, 0),
            ('les-admin-protected-fixture', 'user', '2001-01-01T00:00:00', 1),
        ])
    with httpx.Client(base_url=client.base_url, trust_env=False) as request:
        sessions = '/api/workspace/sessions'
        assert request.get('/api/light/native-auth-policy').status_code == 404
        if not trusted_role:
            denied = request.get('/api/auth/keys')
            assert denied.status_code == 401
            assert denied.headers['x-les-handler'] == 'rust.auth-keys'
        default = request.get(sessions)
        assert default.status_code == (200 if trusted_role else 401)
        assert not database.exists()
        for key, error in [('expired-fixture', 'API key expired'), ('disabled-fixture', 'Invalid or disabled API key')]:
            response = request.get(sessions, headers={'X-API-Key': key})
            assert response.status_code == (200 if trusted_role else 401)
            if not trusted_role:
                assert response.json()['detail'] == error
        user = {'Authorization': 'bEaReR user-fixture', 'Origin': 'http://127.0.0.1:8181'}
        response = request.post('/api/projects', headers=user, json={'name': 'Forbidden'})
        assert response.status_code == 403 and not database.exists()
        assert response.headers['access-control-allow-origin'] == user['Origin']
        assert response.headers['access-control-allow-credentials'] == 'true'
        assert response.headers['vary'] == 'Origin'
        assert request.get(sessions, headers=user).status_code == 200
        assert request.post('/api/projects', headers={'X-API-Key': 'les-admin-protected-fixture'},
                            json={'name': 'Контроль'}).status_code == 200
        with sqlite3.connect(registry) as db:
            db.execute("UPDATE auth_keys SET role='public' WHERE key_value='user-fixture'")
        assert request.get(sessions, headers=user).status_code == 403
        assert client.get(sessions, headers={'X-Forwarded-For': '127.0.0.1'}).status_code == 200
        foreign = request.get(sessions, headers={'X-Forwarded-For':'192.0.2.10'})
        assert foreign.status_code == 401
        created = client.post(sessions, json={'title': 'Живой диалог 🌲'})
        assert created.status_code == 200
        sid = created.json()['session_id']
        assert client.get(f'{sessions}/{sid}').json()['title'] == 'Живой диалог 🌲'


@pytest.mark.parametrize('settings,code', [
    ("TRUSTED_NETWORKS='broken\n", 'AUTH_SETTINGS_INVALID'),
    ('TRUSTED_NETWORKS=${OTHER_NETWORKS}\n', 'AUTH_SETTINGS_EXPANSION_UNSUPPORTED'),
    ('CORS_ALLOWED_ORIGIN_REGEX="(?=unsupported)"\n', 'AUTH_CORS_PATTERN_UNSUPPORTED'),
    ('TRUSTED_PROXY_HEADER="bad header"\n', 'AUTH_PROXY_HEADER_INVALID'),
])
def test_native_auth_invalid_settings_never_delegate_or_grant_default_access(gateway, settings, code):
    client, database, folder = gateway
    (folder/'state/.env').write_text(settings, encoding='utf-8')
    response = client.get('/api/workspace/sessions')
    assert response.status_code == 503 and not database.exists()
    assert response.json()['code'] == code and response.json()['detail']
    assert code in (folder/'servers.log').read_text(encoding='utf-8', errors='replace')
    # A rejected configuration is not cached as a permissive policy. Repairing
    # the owned settings allows the same native process to retry safely.
    native_trust(folder)
    assert client.get('/api/workspace/sessions').status_code == 200


def test_native_auth_custom_policy_and_cors(gateway):
    client, _, folder = gateway
    (folder/'state/.env').write_text(
        "export\tTRUSTED_NETWORKS='192.0.2.0/24'\nTRUSTED_NETWORK_ROLE=user\n"
        "TRUSTED_PROXY_HEADER=x-custom-trust\nCORS_ALLOWED_ORIGINS=\n"
        r"CORS_ALLOWED_ORIGIN_REGEX='https?://127\.0\.0\.1:818[12]'" + '\n', encoding='utf-8')
    with httpx.Client(base_url=client.base_url, trust_env=False) as request:
        sessions = '/api/workspace/sessions'
        assert request.get(sessions).status_code == 401
        assert request.get(sessions, headers={'X-Forwarded-For':'192.0.2.8, 127.0.0.1'}).status_code == 200
        assert request.post('/api/projects', json={'name':'Denied'}, headers={'X-Forwarded-For':'192.0.2.8'}).status_code == 403
        assert request.get(sessions, headers={'X-Real-IP':'192.0.2.9'}).status_code == 200
        assert request.get(sessions, headers={'X-Custom-Trust':'true'}).status_code == 200
        assert request.get(sessions, headers={'X-Les-Trusted-Network':'true'}).status_code == 401
        assert request.get(sessions, headers={'X-Forwarded-For':b'\xff'}).status_code == 401
        for port, allowed in [(8181, True), (8182, True), (8183, False)]:
            origin = f'http://127.0.0.1:{port}'
            response = request.get(sessions, headers={'X-Forwarded-For':'192.0.2.8','Origin':origin})
            assert response.status_code == 200
            assert (response.headers.get('access-control-allow-origin') == origin) == allowed
            preflight = request.options(sessions, headers={'Origin':origin,'Access-Control-Request-Method':'POST',
                                                         'Access-Control-Request-Headers':'Content-Type,X-API-Key'})
            assert preflight.status_code == (200 if allowed else 400)
            if allowed:
                assert preflight.headers['x-les-handler'] == 'rust.auth-policy'
                assert preflight.headers['access-control-allow-origin'] == origin
                assert preflight.headers['access-control-allow-headers'] == 'Content-Type,X-API-Key'
        assert request.options(sessions, headers={'Origin':'http://127.0.0.1:8181',
                                                  'Access-Control-Request-Method':'BREW'}).status_code == 400


def test_invalid_media_upload_does_not_break_the_next_keepalive_request(gateway):
    gateway_client,_,folder=gateway
    native_trust(folder,'admin')
    with httpx.Client(base_url=gateway_client.base_url,trust_env=False,timeout=10) as client:
        def parts():
            yield b'not-json-first-part'
            time.sleep(.1)
            yield b'-last-part'
        for _ in range(8):
            result=client.post('/api/auth/keys',content=parts(),headers={'Content-Type':'text/plain'})
            assert result.status_code==422
            assert client.get('/api/light/instance').status_code==200


def test_native_key_management_preserves_roles_and_serializes_device_binding(gateway):
    gateway_client, _, folder = gateway
    native_trust(folder, 'admin')
    registry = folder/'state/data/les_meta.db'
    registry.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(registry) as db:
        db.execute('DROP TABLE auth_keys')
        db.execute("""CREATE TABLE auth_keys (
            key_value TEXT PRIMARY KEY, holder_name TEXT NOT NULL DEFAULT '',
            role TEXT NOT NULL DEFAULT 'user', is_active INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
        )""")
        db.execute("INSERT INTO auth_keys (key_value,holder_name) VALUES ('previous-fixture','Прежний ключ')")
    with httpx.Client(base_url=gateway_client.base_url, trust_env=False) as client:
        keys, verify = '/api/auth/keys', '/api/auth/verify'
        listing = client.get(keys, headers={'Origin': 'http://127.0.0.1:8181'})
        assert listing.status_code == 200 and listing.headers['x-les-handler'] == 'rust.auth-keys'
        assert listing.headers['cache-control'] == 'no-store'
        assert listing.headers['access-control-allow-origin'] == 'http://127.0.0.1:8181'
        assert listing.json()[0]['holder_name'] == 'Прежний ключ'
        assert listing.json()[0]['device_bound'] == 0 and listing.json()[0]['expires_at'] is None

        def create(key, role='user', **options):
            return client.post(keys, json={'key_value': key, 'role': role, **options})

        plain = client.post(keys, content='{"key_value":"plain-fixture"}', headers={
            'Content-Type': 'text/plain', 'Origin': 'http://127.0.0.1:8181',
        })
        assert plain.status_code == 422
        assert client.post(verify, json={'key':'plain-fixture'}).status_code == 401
        assert create('ordinary-admin-fixture', 'admin').status_code == 200
        protected = create('les-admin-root-fixture', expires_days=1)
        assert protected.json()['role'] == 'admin' and protected.json()['expires_at'] is None
        admin = {'X-API-Key': 'ordinary-admin-fixture'}
        root = {'X-API-Key': 'les-admin-root-fixture'}
        assert client.post(keys, headers=admin, json={'key_value':'denied-root','role':'admin'}).status_code == 403
        assert client.post(keys, headers=root, json={'key_value':'granted-admin','role':'admin'}).status_code == 200
        assert client.post(f'{keys}/toggle', headers=root,
                           json={'key_value':'les-admin-root-fixture','is_active':0}).status_code == 403
        assert client.get(keys, headers={'X-API-Key':'previous-fixture'}).status_code == 403

        key = 'test key # 日本語'
        created = create(key, holder_name='  Читатель  ', expires_days='2')
        assert created.status_code == 200 and created.json()['expires_at']
        assert create(key).status_code == 409
        assert create(key + ' bad', expires_days=None).status_code == 422
        with ThreadPoolExecutor(max_workers=2) as pool:
            replies = list(pool.map(lambda device: client.post(verify, json={'key':key,'fingerprint':device}),
                                    ['first', 'second']))
        assert sorted(item.status_code for item in replies) == [200, 403]
        assert next(item for item in replies if item.is_success).json()['holder'] == 'Читатель'
        bound = next(row for row in client.get(keys).json() if row['key_value'] == key)
        assert bound['device_bound'] == 1
        assert client.post(f'{keys}/reset-device', json={'key_value':key}).status_code == 200
        assert client.post(verify, json={'key':key,'fingerprint':'new-device'}).status_code == 200
        assert client.post(f'{keys}/toggle', json={'key_value':key,'is_active':0}).status_code == 200
        assert client.post(verify, json={'key':key}).status_code == 401
        assert client.post(f'{keys}/delete', json={'key_value':key}).json()['status'] == 'deleted'
        path_key = 'ключ # 日本語'
        assert create(path_key).status_code == 200
        assert client.delete(f'{keys}/{quote(path_key, safe="")}').json()['status'] == 'deleted'
        protected_key = 'les-admin-root-fixture'
        assert client.delete(f'{keys}/{quote(protected_key, safe="")}', headers=admin).status_code == 403
        assert client.delete(f'{keys}/{quote(protected_key, safe="")}').json()['status'] == 'deleted'


def test_native_workspace_and_draft_roundtrip(gateway):
    client, _, _ = gateway
    sessions = '/api/workspace/sessions'
    created = client.post(sessions, json={'title': 'Первый диалог'}).raise_for_status().json()
    sid = created['session_id']
    session = f'{sessions}/{sid}'
    draft = f'{session}/draft'

    assert client.get(sessions).raise_for_status().json()['sessions'][0] == created
    updated = client.patch(session, json={'title': 'Второй диалог'}).raise_for_status().json()
    assert updated['title'] == 'Второй диалог'
    assert client.get(session).raise_for_status().json() == updated
    assert client.get(draft).raise_for_status().json() == {'revision': 0, 'text': '', 'attachment': None}

    content = {
        'revision': 0, 'text': '  日本語 и пробелы 🌲\n\t',
        'attachment': {'attachment_id': 'read_123456789abc', 'name': 'Исходная таблица.xlsx'},
    }
    response = client.put(draft, json=content, headers={'Origin': 'http://127.0.0.1:8181'}).raise_for_status()
    saved = {**content, 'revision': 1}
    assert response.json() == saved
    assert response.headers['access-control-allow-origin'] == 'http://127.0.0.1:8181'
    assert client.put(draft, json=content).status_code == 409
    assert client.get(draft).raise_for_status().json() == saved
    assert client.get(session).raise_for_status().json() == updated
    empty = {'revision': 1, 'text': '', 'attachment': None}
    assert client.put(draft, json=empty).raise_for_status().json() == {**empty, 'revision': 2}
    assert client.get(draft).raise_for_status().json() == {**empty, 'revision': 2}


def test_native_workspace_rejects_invalid_ownership_and_payloads(gateway):
    client, database, _ = gateway
    sessions = '/api/workspace/sessions'
    missing = f'{sessions}/missing'
    assert client.get(missing).status_code == 404
    assert client.get(f'{missing}/draft').status_code == 404
    assert not database.exists()
    sid = client.post(sessions, json={}).raise_for_status().json()['session_id']
    session = f'{sessions}/{sid}'
    draft = f'{session}/draft'

    for change in [{'scope': {'scope_type': 'none', 'dataset_ids': ['foreign']}}, {'project_id': 4}]:
        assert client.patch(session, json=change).status_code == 422
    assert client.post(sessions, json={'session_id': sid}).status_code == 409
    assert client.post(sessions, json={'project_id': 999}).status_code == 404
    assert client.post(sessions, json={'session_id': '../bad'}).status_code == 422

    payload = {'revision': 0, 'text': 'Проверка'}
    for change in [
        {'revision': -1}, {'text': 'x' * 20001},
        {'attachment': {'attachment_id': '../secret', 'name': 'X'}}, {'source_path': 'private'},
    ]:
        assert client.put(draft, json={**payload, **change}).status_code == 422
    assert client.put(f'{missing}/draft', json=payload).status_code == 404
    assert client.get(draft).raise_for_status().json() == {'revision': 0, 'text': '', 'attachment': None}


def test_native_session_history_and_draft_routes_require_authentication(gateway):
    client, database, _ = gateway
    sessions = '/api/workspace/sessions'
    session = f'{sessions}/missing'
    with httpx.Client(base_url=client.base_url, trust_env=False) as anonymous:
        for method, path in [
            ('GET', sessions), ('POST', sessions), ('GET', session), ('PATCH', session),
            ('GET', f'{session}/draft'), ('PUT', f'{session}/draft'),
            ('GET', '/api/chat/history'), ('GET', '/api/chat/sessions'), ('GET', '/api/chat/learning'),
            ('GET', '/api/workspace/memory'), ('PATCH', '/api/workspace/memory/1'), ('DELETE', '/api/workspace/memory/1'),
        ]:
            assert anonymous.request(method, path).status_code == 401
    assert not database.exists()


def test_failed_draft_write_leaves_saved_text_and_returns_recovery_message(gateway):
    client, database, _ = gateway
    sid = client.post('/api/workspace/sessions', json={}).raise_for_status().json()['session_id']
    draft = f'/api/workspace/sessions/{sid}/draft'
    saved = client.put(draft, json={'revision': 0, 'text': 'Сохранённый текст'}).raise_for_status().json()
    with sqlite3.connect(database) as db:
        db.executescript("""
            CREATE TRIGGER reject_draft_update BEFORE UPDATE ON les_chat_drafts BEGIN
                SELECT RAISE(ABORT, 'fixture refusal');
            END;
        """)

    response = client.put(draft, json={'revision': 1, 'text': 'Новый текст'})
    assert response.status_code == 503
    assert 'Текст остаётся в этом окне' in response.json()['detail']
    assert client.get(draft).raise_for_status().json() == saved


def test_native_history_returns_an_error_when_storage_cannot_be_opened(gateway):
    client, database, _ = gateway
    database.mkdir()
    result = client.get('/api/chat/history', params={'session_id': 'known'})
    assert result.status_code == 503
    assert 'Переписка не удалена' in result.json()['detail']


def test_native_database_wait_does_not_block_http_event_loop(gateway):
    client,database,_=gateway
    sid=client.post('/api/workspace/sessions',json={}).json()['session_id']
    with sqlite3.connect(database) as lock:
        lock.execute('BEGIN IMMEDIATE')
        with ThreadPoolExecutor(max_workers=1) as pool:
            future=pool.submit(client.put,f'/api/workspace/sessions/{sid}/draft',json={'revision':0,'text':'preserved'})
            try:
                time.sleep(.1)
                assert not future.done()
                started=time.monotonic()
                assert client.get('/api/light/instance').status_code==200
                assert time.monotonic()-started<1
            finally:lock.rollback()
            assert future.result(timeout=5).status_code==200


def test_many_native_http_writers_keep_one_draft_revision(gateway):
    client,_,_=gateway
    sid=client.post('/api/workspace/sessions',json={}).json()['session_id']
    path=f'/api/workspace/sessions/{sid}/draft'
    with ThreadPoolExecutor(max_workers=20) as pool:
        responses=list(pool.map(lambda index:client.put(path,json={'revision':0,'text':f'window-{index}'}),range(20)))
    assert [response.status_code for response in responses].count(200)==1
    assert [response.status_code for response in responses].count(409)==19
    assert client.get(path).json()['revision']==1


def test_native_projects_keep_admin_boundary_and_project_links(gateway):
    client,database,_=gateway
    with httpx.Client(base_url=client.base_url,trust_env=False,headers={'X-API-Key':'user-fixture'}) as user:
        assert user.post('/api/projects',json={'name':'Forbidden'}).status_code==403
        assert not database.exists()
        assert user.get('/api/projects').status_code==200
    response=client.post('/api/projects',json={'name':'  Корпус 🌲 ', 'code':' Шифр ', 'address':None})
    assert response.status_code==200 and response.headers['x-les-handler']=='rust.catalog'
    project=response.json();pid=project['id']
    assert project['name']=='Корпус 🌲' and project['code']=='Шифр' and project['address']==''
    link=client.post(f'/api/projects/{pid}/links',json={'kind':'dataset','ref':' набор #1 '}).json()
    assert link['ref']=='набор #1'
    assert client.get(f'/api/projects/{pid}').json()['links']==[link]
    assert client.get(f'/api/projects/{pid}/links?kind=dataset').json()=={'links':[link]}
    session=client.post('/api/workspace/sessions',json={'project_id':pid}).json()
    assert session['scope']['dataset_ids']==['набор #1']
    assert client.patch(f'/api/projects/{pid}',json={'status':'unknown'}).status_code==400
    with httpx.Client(base_url=client.base_url,trust_env=False,headers={'X-API-Key':'user-fixture'}) as user:
        assert user.delete(f'/api/projects/{pid}').status_code==403
        assert user.patch(f'/api/projects/{pid}',json={'status':'archived'}).status_code==403
    assert client.request('DELETE',f'/api/projects/{pid}/links',json={'kind':'dataset','ref':'набор #1'}).json()=={'unlinked':True}
    assert client.delete(f'/api/projects/{pid}').json()=={'deleted':True}
    assert client.get(f'/api/projects/{pid}').status_code==404


def test_native_note_scope_update_disable_delete_and_legacy_migration(gateway):
    client,database,_=gateway
    p1=client.post('/api/projects',json={'name':'One'}).json()['id']
    p2=client.post('/api/projects',json={'name':'Two'}).json()['id']
    with sqlite3.connect(database) as conn:
        conn.execute('CREATE TABLE les_notes(id INTEGER PRIMARY KEY,text TEXT NOT NULL,dataset_filter TEXT,created_at REAL,project_id INTEGER,auto INTEGER)')
        conn.executemany("INSERT INTO les_notes VALUES (?,?, '',1,?,1)",[(1,'One',p1),(2,'Two',p2)])
    response=client.get(f'/api/workspace/memory?project_id={p1}')
    assert response.status_code==200 and response.headers['x-les-handler']=='rust.catalog'
    assert [row['id'] for row in response.json()['notes']]==[1]
    path='/api/workspace/memory/1'
    assert client.patch(path, json={'text': 'Missing project scope'}).status_code == 422
    for text in (' ', 'x' * 2001):
        assert client.patch(path, json={'project_id': p1, 'text': text}).status_code == 422
    assert client.patch(path,json={'project_id':p2,'text':'leak'}).status_code==404
    changed=client.patch(path,json={'project_id':p1,'text':' 日本語 🌲 ','enabled':False}).json()
    assert changed['text']=='日本語 🌲' and changed['auto']==0 and changed['enabled']==0
    assert client.patch(path,json={'project_id':999,'enabled':True}).status_code==404
    assert client.delete(path,params={'project_id':p2}).status_code==404
    assert client.delete(path).status_code==422
    assert client.delete(path,params={'project_id':p1}).json()=={'deleted':True}
    assert [row['id'] for row in client.get(f'/api/workspace/memory?project_id={p2}').json()['notes']]==[2]


def test_native_context_edit_forget_keeps_history_and_cas(gateway):
    client,database,_=gateway
    assert client.get('/api/workspace/memory/context/absent').status_code==404
    assert not database.exists()
    sid=client.post('/api/workspace/sessions',json={}).json()['session_id']
    path=f'/api/workspace/memory/context/{sid}'
    with sqlite3.connect(database) as conn:
        conn.execute('CREATE TABLE chat_history(id INTEGER PRIMARY KEY,session_id TEXT,question TEXT,answer TEXT,success INTEGER)')
        conn.executemany('INSERT INTO chat_history VALUES (?,?,?,?,?)',[(i,sid,f'Вопрос {i}','Ответ',1) for i in range(1,9)])
    before=client.get(path).json()
    assert before['remembered_turns']==8 and before['revision']==0
    response=client.patch(path,json={'expected_revision':0,'summary':'  日本語 🌲  ','auto_summary':False})
    assert response.status_code==200 and response.headers['x-les-handler']=='rust.catalog'
    assert response.json()['summary']=='日本語 🌲' and response.json()['model_revision']=='user_edit'
    assert client.patch(path,json={'expected_revision':0,'enabled':False}).status_code==409
    assert client.patch(path,json={'expected_revision':1,'summary':'x'*2201}).status_code==422
    forgotten=client.post(path+'/forget',json={'expected_revision':1}).json()
    assert forgotten['cutoff_id']==8 and forgotten['through_id']==8 and forgotten['summary']=='' and forgotten['revision']==2
    assert client.get(path).json()['remembered_turns']==0
    with sqlite3.connect(database) as conn:assert conn.execute('SELECT count(*) FROM chat_history').fetchone()[0]==8


def test_native_context_report_and_isolation_are_scoped_and_redact_private_sections(gateway):
    from dataclasses import replace
    from proxy.services.chat_evidence_context import (
        confirm_context_delivery, govern_inference_messages, prepared_context_trace,
    )
    from proxy.services.model_execution_preset_service import _FACTORY_9B

    client, database, _ = gateway
    sid = client.post('/api/workspace/sessions', json={}).json()['session_id']
    other = client.post('/api/workspace/sessions', json={}).json()['session_id']
    path = f'/api/workspace/memory/context/{sid}'
    visible_text = '[Источник 1] Лист проекта\nПроверяемая цитата 🌲'
    evidence = (visible_text, '[Источник 2] ' + 'Длинный файл ' * 5000)
    source_map = [
        {'index': 1, 'doc_name': 'Проект 東京.pdf', 'source_page': 9, 'locator': {'source_sha256': 'a'*64, 'path': 'private-path'}},
        {'index': 2, 'doc_name': 'Длинный файл.docx'},
    ]
    _, packet = govern_inference_messages(
        preset=replace(_FACTORY_9B, input_token_limit=4000), profile_prefix='private-profile',
        request_payload='private-question', evidence=evidence, source_map=source_map,
    )
    call = prepared_context_trace(packet, purpose='answer', source_map=source_map, evidence=evidence)
    prepared = dict(call)
    confirm_context_delivery(call, {'prompt_tokens': 234})
    call['produced_answer'] = True
    trace = {'context_governor': {'calls': [call, prepared]}}
    with sqlite3.connect(database) as conn:
        conn.execute('CREATE TABLE chat_history(id INTEGER PRIMARY KEY,session_id TEXT,question TEXT,answer TEXT,retrieval_trace_json TEXT)')
        conn.execute('INSERT INTO chat_history VALUES (1,?,?,?,?)', (sid, 'Вопрос', 'Ответ', json.dumps(trace)))
    assert client.get(f'/api/workspace/memory/context/{other}/report?history_id=1').status_code == 404
    assert client.put(f'/api/workspace/memory/context/{other}/messages',
                      json={'history_id': 1, 'role': 'assistant', 'excluded': True}).status_code == 404
    response = client.get(path + '/report', params={'history_id': 1})
    assert response.status_code == 200 and response.headers['x-les-handler'] == 'rust.catalog'
    actual, unused = response.json()['calls']
    assert actual['delivery'] == 'confirmed' and actual['produced_answer'] and actual['provider_prompt_tokens'] == 234
    assert unused['delivery'] == 'prepared' and unused['provider_prompt_tokens'] is None
    assert actual['sources'][0]['model_excerpt'] == visible_text
    assert actual['sources'][0]['source_page'] == 9
    assert actual['omitted_sources'] == [{'index': 2, 'doc_name': 'Длинный файл.docx'}]
    assert actual['free'] == actual['budget'] - actual['used']
    assert 'private-' not in response.text
    assert 'Длинный файл Длинный файл' not in response.text

    def native_block(index, text):
        return {'schema': 'les.evidence-block.v1', 'source_index': index, 'plain_excerpt': True, 'text': text}

    row = 'S18R1 C1: 48,3 м²'
    other_row = 'S21R1 C1: 52,7 м²'
    group = {'schema': 'les.evidence-unit.v1', 'blocks': [native_block(18, row), native_block(21, other_row)]}
    native = {**call, 'purpose': 'native_chat', 'visible_sources': [{'index': 18, 'doc_name': 'Экспликация.xlsx'},
                                                                      {'index': 21, 'doc_name': 'Экспликация.xlsx'}],
              'sections': [{'kind': 'evidence', 'tokens': 40, 'objects': [{'text': row + '\n\n' + other_row, 'payload': group}]},
                           {'kind': 'working_memory', 'tokens': 30, 'objects': [{'text': 'private-memory'}]}]}
    historical_native = {'contexts': [{'delivery': 'confirmed', 'context': native}]}
    with sqlite3.connect(database) as conn:
        conn.execute('INSERT INTO chat_history VALUES (2,?,?,?,?)', (sid, 'Вопрос', 'Ответ', json.dumps(historical_native)))
    response = client.get(path + '/report', params={'history_id': 2})
    actual, = response.json()['calls']
    assert actual['purpose'] == 'native_chat' and actual['delivery'] == 'confirmed'
    assert [source['model_excerpt'] for source in actual['sources']] == [row, other_row]
    assert 'private-memory' not in response.text

    assert client.get(path + '/messages').json() == []
    change = {'history_id': 1, 'role': 'assistant', 'excluded': True}
    assert client.put(path + '/messages', json=change).json() == [{'history_id': 1, 'role': 'assistant'}]
    assert client.put(path + '/messages', json=change).status_code == 200
    assert client.get(path).json()['revision'] == 1
    assert client.get(path + '/messages').json() == [{'history_id': 1, 'role': 'assistant'}]
    assert client.put(path + '/messages', json={**change, 'excluded': False}).json() == []


def test_native_agent_state_persists_plain_markdown_and_undo(gateway):
    client,database,folder=gateway
    path='/api/workspace/agent-state'
    def state_files():
        return {p.relative_to(folder/'state'):p.read_bytes() for p in (folder/'state').rglob('*') if p.is_file()}
    before = state_files()  # The fixture now owns its real native key registry.
    assert client.get(path).status_code==200 and state_files()==before
    body={'action':'save','area':'user','project_id':0,'expected_revision':'missing','text':'Русский 🌲\n\nПредпочтения 日本語'}
    saved=client.post(path,json=body)
    assert saved.status_code==200 and saved.headers['x-les-handler']=='rust.agent-state'
    assert (folder/'state/agent/USER.md').read_text(encoding='utf-8')==body['text']
    assert client.post(path,json=body).status_code==409
    assert client.get(path,params={'action':'read','area':'user'}).json()['text']==body['text']
    version=client.get(path,params={'action':'version','area':'user','history_id':saved.json()['history_id']}).json()
    assert version['text']==body['text'] and version['actor']=='user'
    response=client.post(path,json={'action':'restore','area':'user','expected_revision':saved.json()['revision'],'history_id':saved.json()['history_id'],'side':'before'})
    assert response.status_code==200 and response.json()['revision']=='missing'
    assert not (folder/'state/agent/USER.md').exists()
    assert not database.exists()


def test_native_deleted_file_is_discoverable_and_export_keeps_utf8_bytes(gateway):
    client,_,folder=gateway
    path='/api/workspace/agent-state'; name='notes/План 日本語.md'; original='\ufeffПлан 🌲\r\n'
    saved=client.post(path,json={'action':'save','area':'files','path':name,'text':original,'expected_revision':'missing'})
    assert saved.status_code==200
    revision=saved.json()['revision']
    exported=client.get(path,params={'action':'export','area':'files','path':name,'expected_revision':revision})
    assert exported.status_code==200 and exported.json()['text'].encode('utf-8')==original.encode('utf-8')
    assert client.get(path,params={'action':'export','area':'files','path':name,'expected_revision':'missing'}).status_code==409
    removed=client.post(path,json={'action':'delete','area':'files','path':name,'expected_revision':revision})
    assert removed.status_code==200 and removed.json()['revision']=='missing'
    listed=client.get(path,params={'action':'list','include_deleted':'true'}).json()['files']
    assert listed[0]['path']==name and listed[0]['exists'] is False
    assert client.get(path,params={'action':'list','include_deleted':'perhaps'}).status_code==422
    restored=client.post(path,json={'action':'restore','area':'files','path':name,'expected_revision':'missing','history_id':removed.json()['history_id'],'side':'before'})
    assert restored.status_code==200
    assert (folder/'state/agent/workspaces/0'/name).read_bytes()==original.encode('utf-8')


def test_native_agent_files_are_scoped_and_never_write_source_paths(gateway):
    client,_,folder=gateway
    p1=client.post('/api/projects',json={'name':'One'}).json()['id']
    p2=client.post('/api/projects',json={'name':'Two'}).json()['id']
    path='/api/workspace/agent-state'
    first=client.post(path,json={'action':'save','project_id':p1,'area':'memory','expected_revision':'missing','text':'Only One'})
    assert first.status_code==200
    bundle=client.get(path,params={'project_id':p2}).json()
    assert all(d['text']!='Only One' for d in bundle['documents'])
    assert client.get(path,params={'project_id':9999}).status_code==404
    source=folder/'source.txt';source.write_text('Read-only source')
    for bad in ['../source.txt',str(source),'a:secret','CON.txt']:
        assert client.post(path,json={'action':'save','area':'files','path':bad,'expected_revision':'missing','text':'overwrite'}).status_code==422
    assert source.read_text()=='Read-only source'
    work=client.post(path,json={'action':'save','area':'files','path':'notes/План #1.md','expected_revision':'missing','text':'Before 日本語'})
    assert work.status_code==200
    changed=client.post(path,json={'action':'edit','area':'files','path':'notes/План #1.md','expected_revision':work.json()['revision'],'old_text':'Before','new_text':'After'})
    assert changed.status_code==200
    assert client.get(path,params={'action':'list'}).json()['files'][0]['path']=='notes/План #1.md'


def test_native_model_listing_and_history_migration(gateway):
    from datetime import datetime, timedelta, timezone
    from backend.workspace_native import catalog_call
    from proxy.services.model_connection_contracts import (
        CapabilityName, CapabilityObservation, CapabilitySnapshot, CapabilityState,
        ConnectionLocality, ConnectionRole,
    )
    from proxy.services.model_connection_registry_service import ModelConnectionRegistry
    client, database, folder = gateway
    native_trust(folder)
    # This fixture owns its keys and model registry; it never reads the working LES.
    key_path = folder/'state/data/les_meta.db'
    key_path.parent.mkdir(parents=True, exist_ok=True)
    with sqlite3.connect(key_path) as db:
        db.execute('DROP TABLE auth_keys')
        db.execute('CREATE TABLE auth_keys(key_value TEXT,role TEXT,expires_at TEXT,is_active INTEGER)')
        db.executemany('INSERT INTO auth_keys VALUES (?,?,?,?)',[
            ('approved-fixture','admin',None,1),('user-fixture','user',None,1)])
    env_path = folder/'state/.env'
    env_path.write_text('TRUSTED_NETWORKS=\nLES_MODEL_CONNECTION_TEST_API_KEY=fixture-never-return-this\n', encoding='utf-8')
    registry = ModelConnectionRegistry(database)
    revision = registry.create_connection(display_name='Модель 日本語 🌲',base_url='http://127.0.0.1:11434/v1',
        model_id='fixture:9b',locality=ConnectionLocality.LOOPBACK,requested_context_tokens=24576,
        secret_ref='env:LES_MODEL_CONNECTION_TEST_API_KEY',extension_type='ollama',actor='admin:test')
    registry.bind_role(ConnectionRole.ANSWER, revision.revision_id, expected_binding_revision=None, actor='admin:test')
    observed = datetime(2026,10,1,tzinfo=timezone.utc)
    registry.save_capability_snapshot(CapabilitySnapshot('cap:fixture',revision.revision_id,(
        CapabilityObservation(CapabilityName.CHAT_COMPLETIONS,CapabilityState.SUPPORTED,'probe',observed,'http_200'),
    ),observed,observed+timedelta(days=1),{}),actor='admin:test')
    templates = client.get('/api/model-connections/templates').raise_for_status()
    assert templates.headers['x-les-handler']=='rust.model-registry'
    assert any(t['template_id']=='ollama' for t in templates.json()['templates'])
    listing=client.get('/api/model-connections').raise_for_status()
    assert listing.headers['x-les-handler']=='rust.model-registry'
    assert listing.headers['cache-control']=='no-store'
    model, = listing.json()['connections']
    assert model == {
        'connection_id': revision.connection_id, 'revision_id': revision.revision_id, 'revision_no': 1,
        'display_name': 'Модель 日本語 🌲', 'model_id': 'fixture:9b',
        'base_url': 'http://127.0.0.1:11434/v1', 'protocol': revision.protocol,
        'locality': 'loopback', 'requested_context_tokens': 24576, 'extension_type': 'ollama',
        'enabled': True, 'created_at': revision.created_at, 'created_by': 'admin:test',
        'secret_status': 'configured',
        'capabilities': [{'name': 'chat_completions', 'state': 'supported', 'evidence_source': 'probe',
                          'observed_at': observed.isoformat(), 'detail': 'http_200'}],
    }
    assert listing.json()['bindings']['answer']['connection_revision_id']==revision.revision_id
    assert 'secret_ref' not in listing.text and 'fixture-never-return-this' not in listing.text
    assert client.get('/api/model-connections',headers={'X-API-Key':'user-fixture'}).status_code==403
    # Legacy schemas migrate in Rust and keep a failed tool read distinct from success.
    with sqlite3.connect(database) as db:
        db.execute('CREATE TABLE chat_history(id INTEGER PRIMARY KEY,timestamp TEXT,question TEXT,answer TEXT,sources TEXT,crag_status TEXT,latency_sec REAL,tokens INTEGER,session_id TEXT)')
        db.execute("INSERT INTO chat_history VALUES(1,'2026-10-01','Вопрос 日本語','Ответ','doc:1','UNVALIDATED',1,2,'chat:fixture')")
    messages=client.get('/api/chat/history',params={'session_id':'chat:fixture'}).raise_for_status()
    assert messages.headers['x-les-handler']=='rust.chat-history'
    assert messages.json()[-1]['text']=='Ответ'
    assert client.get('/api/chat/learning').json()[0]['id']==1
    assert client.get('/api/chat/learning',params={'confirmed_only':True}).json()==[]
    key=catalog_call(database,'chat_history_begin',safe_fallback='',session_id='chat:fixture',question='Прочитай PDF',attachment_context='')
    failure={'code':'PDF_REVISION_CHANGED','detail':'PDF изменился. Проверка остановлена.'}
    catalog_call(database,'chat_history_checkpoint',id=key,event='error',error=failure)
    answer=client.get('/api/chat/history',params={'session_id':'chat:fixture'}).json()[-1]
    assert answer['text']=='' and answer['crag']=='FAILED' and answer['meta']['error']==failure
    assert [row['id'] for row in client.get('/api/chat/learning').json()]==[1]
    sessions=client.get('/api/chat/sessions').raise_for_status().json()
    assert sessions[0]['session_id']=='chat:fixture' and sessions[0]['msg_count']==2
    assert client.get('/api/chat/history?limit=oops').status_code==422
    assert client.get('/api/chat/learning?confirmed_only=oops').status_code==422


def test_native_cold_start_and_restart_without_any_python_server(tmp_path):
    from backend.workspace_native import catalog_call
    executable=os.getenv('LES_TEST_NATIVE_API')
    if not executable:
        pytest.skip('Build les-api for the cold native startup gate')
    state=tmp_path/'state'
    (state/'data').mkdir(parents=True)
    (state/'.env').write_text('TRUSTED_NETWORKS=\n',encoding='utf-8')
    database=state/'data/meta.db'
    with sqlite3.connect(state/'data/les_meta.db') as db:
        db.execute('CREATE TABLE auth_keys(key_value TEXT,role TEXT,expires_at TEXT,is_active INTEGER)')
        db.executemany('INSERT INTO auth_keys VALUES(?,?,?,?)',[
            ('admin-cold-fixture','admin',None,1),('user-cold-fixture','user',None,1)])
    frontend=static_frontend(tmp_path)
    listen=free_port()
    command=[executable,'--listen',f'127.0.0.1:{listen}','--database',str(database),'--state',str(state),'--frontend-assets',str(frontend)]
    environment={**os.environ,'LES_ENV_PATH':str(state/'.env'),
                 'PYTHONHOME':str(tmp_path/'missing-python'),'PYTHONPATH':str(tmp_path/'missing-python')}
    log=(tmp_path/'native-server.log').open('wb')
    children=[]
    def start():
        child=subprocess.Popen(command,cwd=tmp_path,env=environment,stdout=log,stderr=subprocess.STDOUT,
                               creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0))
        children.append(child)
        wait_for(lambda:client.get('/api/model-connections/templates').status_code==200)
        return child
    with httpx.Client(base_url=f'http://127.0.0.1:{listen}',headers={'X-API-Key':'admin-cold-fixture'},
                      trust_env=False,timeout=10) as client:
        try:
            child=start()
            assert client.get('/api/model-connections').json()=={
                'connections':[], 'bindings':{'answer':None,'embeddings':None,'local_fallback':None}}
            assert client.get('/api/model-connections',headers={'X-API-Key':'user-cold-fixture'}).status_code==403
            assert client.get('/api/model-connections',headers={'X-API-Key':''}).status_code==401
            assert client.get('/api/workspace/sessions').status_code==200
            created=client.post('/api/workspace/sessions',json={'title':'После перезапуска 日本語'}).raise_for_status().json()
            sid=created['session_id']
            key=catalog_call(database,'chat_history_begin',safe_fallback='',session_id=sid,question='Прочитай PDF',attachment_context='')
            reason={'code':'PDF_PAGE_INCOMPLETE','detail':'Страница PDF прочитана не полностью.'}
            catalog_call(database,'chat_history_checkpoint',id=key,event='error',error=reason)
            before=client.get('/api/chat/history',params={'session_id':sid}).raise_for_status().json()
            assert before[-1]['meta']['error']==reason
            assert client.get('/app/').status_code==200
            assert client.get('/api/light/native-auth-policy').status_code==404
            child.kill();child.wait(timeout=10)
            start()
            after=client.get('/api/chat/history',params={'session_id':sid}).raise_for_status().json()
            assert after==before
            assert client.get(f'/api/workspace/sessions/{sid}').json()['title']=='После перезапуска 日本語'
            assert client.get('/api/chat/sessions').json()[0]['session_id']==sid
            # The retained routes are still unavailable, never reported as native functionality.
            unsupported = client.get('/unported-fixture-route')
            assert unsupported.status_code == 501
            assert unsupported.json()['code'] == 'NATIVE_ROUTE_NOT_AVAILABLE'
        finally:
            for child in reversed(children):
                if child.poll() is None:child.kill()
                child.wait(timeout=10)
            log.close()


def test_native_first_start_key_setup_and_key_only_restart_without_python(tmp_path):
    executable = os.getenv('LES_TEST_NATIVE_API')
    if not executable:
        pytest.skip('Build les-api for native access bootstrap')
    state = tmp_path/'state'; (state/'data').mkdir(parents=True)
    database = state/'data/meta.db'
    listen = free_port()
    command = [executable, '--listen', f'127.0.0.1:{listen}', '--database', str(database), '--state', str(state)]
    environment = {k:v for k,v in os.environ.items() if not k.startswith(('TRUSTED_', 'CORS_'))}
    environment.update(LES_ENV_PATH=str(state/'.env'), PYTHONHOME=str(tmp_path/'absent'), PYTHONPATH=str(tmp_path/'absent'))
    children = []
    with (tmp_path/'cold-access.log').open('wb') as log, httpx.Client(base_url=f'http://127.0.0.1:{listen}', trust_env=False) as client:
        def start():
            child = subprocess.Popen(command, cwd=tmp_path, env=environment, stdout=log, stderr=log,
                                     creationflags=getattr(subprocess,'CREATE_NO_WINDOW',0))
            children.append(child)
            wait_for(lambda: client.get('/api/model-connections/templates').status_code in (200,401))
            return child
        try:
            child = start()
            assert not database.exists()
            assert client.get('/api/auth/keys').raise_for_status().json() == []
            key = 'cold-autonomous-user-fixture'
            assert client.post('/api/auth/keys', json={'key_value':key,'role':'user'}).status_code == 200
            assert client.get('/api/workspace/sessions', headers={'X-Forwarded-For':'192.0.2.1'}).status_code == 401
            child.kill(); child.wait(timeout=10)
            (state/'.env').write_text("export 'TRUSTED_NETWORKS'='' # ${comment is not a value}\nTRUSTED_PROXY_NETWORKS=''\n", encoding='utf-8')
            start()
            assert client.get('/api/workspace/sessions').status_code == 401
            assert client.get('/api/workspace/sessions', headers={'X-Les-Trusted-Network':'true','X-Forwarded-For':'127.0.0.1'}).status_code == 401
            assert client.get('/api/workspace/sessions', headers={'X-API-Key':key}).status_code == 200
            assert client.post('/api/projects', headers={'X-API-Key':key}, json={'name':'Denied'}).status_code == 403
            for path in ('native-auth-policy','native-authorization','native-admin-authorization'):
                assert client.get('/api/light/'+path).status_code == 404
            assert not (state/'native-auth-policy.json').exists()
        finally:
            for child in reversed(children):
                if child.poll() is None: child.kill()
                child.wait(timeout=10)


@pytest.mark.parametrize('policy', [b'{}',b'x'*16385,b'{"schema":"les.native-auth-policy.v1","compatible":false}'])
def test_invalid_native_startup_policy_never_starts_or_creates_database(tmp_path,policy):
    executable=os.getenv('LES_TEST_NATIVE_API')
    if not executable:pytest.skip('Build les-api for startup policy validation')
    file=tmp_path/'policy.json';file.write_bytes(policy)
    listen=free_port()
    result=subprocess.run([executable,'--listen',f'127.0.0.1:{listen}','--database',str(tmp_path/'never-created.db'),'--state',str(tmp_path),'--auth-policy-file',str(file)],
        cwd=tmp_path,capture_output=True,timeout=10)
    assert result.returncode==1 and b'native_api_configuration_rejected' in result.stderr
    assert not (tmp_path/'never-created.db').exists()


def test_folder_workspace_shares_origin_without_qdrant(gateway):
    client, _, directory = gateway
    folder = directory / 'Рабочая папка'
    folder.mkdir()
    original = folder / 'Проверка.txt'
    original.write_text('Исходная высота 17 метров.', encoding='utf-8')
    assert client.get('/folders/').status_code == 200
    legacy_search = '/qdrant-visualizer/search.html?q=pressure&dataset=fixture'
    link = client.get(legacy_search, follow_redirects=False)
    assert link.status_code == 307 and link.headers['location'] == '/folders/?q=pressure&dataset=fixture'
    user_headers = {'X-API-Key':'user-fixture'}
    library_only = client.get(legacy_search, headers=user_headers, follow_redirects=False).raise_for_status()
    assert 'id="lab-form"' in library_only.text
    assert 'id="lab-mode"' not in library_only.text
    assert client.get('/folders/api/status', headers=user_headers).status_code == 403
    assert client.get('/folders/app.js').status_code == 200
    renderer = client.get('/folders/forest3d.js').text
    for module in ('three.module.min.js', 'OrbitControls.js'):
        assert f"./vendor/{module}" in renderer
        assert 'application/javascript' in client.get(f'/folders/vendor/{module}').headers['content-type']
    assert 'https://' not in renderer
    assert client.post('/folders/api/switch-root', json={'path':str(folder)}).status_code == 202
    wait_for(lambda: client.get('/folders/api/status').json()['phase'] == 'ready')
    hit = client.get('/folders/api/search', params={'q':'высота'}).json()['hits'][0]
    original.write_text('Высота теперь 29 метров.', encoding='utf-8')
    reply = client.post(f"/folders/api/file/{hit['id']}/ask", json={'question':'высота'})
    assert '29 метров' in reply.json()['citations'][0]['text']
    assert not (directory/'state/qdrant').exists()


def test_folder_reuses_unchanged_files_across_roots_and_returns_public_workspace_evidence(gateway):
    client, _, directory = gateway
    alpha, beta = directory / 'Alpha', directory / 'Beta'
    alpha.mkdir()
    beta.mkdir()
    existing = alpha / '001.txt'
    existing.write_text('Резервная панель ОВ-673. Требование 31 Па.', encoding='utf-8')
    (beta / '002.txt').write_text('Приёмка воздуховода ТК-881. Допуск 16 Па.', encoding='utf-8')
    base = '/folders/api'

    def scan(path, file_count, route):
        response = client.post(base + route, json={'path':str(path)}) if path else client.post(base + route)
        assert response.status_code == 202
        def ready():
            state = client.get(base + '/status').raise_for_status().json()
            return state if state['phase'] == 'ready' and state['total_files'] == file_count else None
        return wait_for(ready)

    def lookup(query):
        hits = client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']
        return hits[0]

    scan(alpha, 1, '/add-root')
    first = lookup('ОВ-673')
    status = scan(beta, 2, '/add-root')
    assert status['text_total'] == 1
    assert lookup('ОВ-673')['id'] == first['id']
    kept = lookup('ТК-881')['id']
    assert scan(None, 2, '/reindex')['text_total'] == 0
    existing.write_text('Резервная панель ОВ-673. Уточнённое требование 35 Па.', encoding='utf-8')
    assert scan(None, 2, '/reindex')['text_total'] == 1
    assert lookup('ТК-881')['id'] == kept
    assert lookup('ОВ-673')['id'] != first['id']
    case = {'tool':'search_workspace','args':{'q':'ОВ-673'}}
    answer = client.post('/api/rag/sources/call', json=case).raise_for_status().json()
    folder = answer['result']['folder']
    assert folder['documents'][0]['rel_path'].replace('\\', '/').endswith('Alpha/001.txt')
    assert '35 Па' in folder['passages'][0]['text']
    source = folder['passages'][0]['source']
    assert source['source_sha256'] == hashlib.sha256(existing.read_bytes()).hexdigest()
    assert client.get(source['url']).raise_for_status().content == existing.read_bytes()
    restricted = client.post('/api/rag/sources/call', json=case, headers={'X-API-Key':'user-fixture'}).raise_for_status()
    assert restricted.json()['result']['folder']['code'] == 'FOLDER_ADMIN_REQUIRED'


def test_folder_reads_mime_in_saved_mail_and_inside_a_nested_archive(gateway):
    from email.message import EmailMessage
    from io import BytesIO
    from zipfile import ZipFile

    client, _, directory = gateway
    root = directory / 'Saved mail'
    root.mkdir()
    mail = EmailMessage()
    mail['Subject'] = 'Re: notes'
    mail.set_content('Quartz interlock approved.', cte='base64')
    original = mail.as_bytes()
    (root / '117.eml').write_bytes(original)
    mail.set_content('Copper diaphragm tested.', cte='base64')
    inner = BytesIO()
    with ZipFile(inner, 'w') as archive:
        archive.writestr('841.eml', mail.as_bytes())
    with ZipFile(root / '713.zip', 'w') as archive:
        archive.writestr('605.zip', inner.getvalue())
    (root / '230.txt').write_text('Inspection register.', encoding='utf-8')
    base = '/folders/api'

    def search(query):
        return client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']

    def ready():
        return wait_for(lambda: client.get(base + '/status').json()['phase'] == 'ready')

    client.post(base + '/add-root', json={'path':str(root)}).raise_for_status()
    ready()
    kept, = search('Inspection register')
    for query, name, contents in [
        ('Quartz interlock','117.eml',original),
        ('Copper diaphragm','713.zip',inner.getvalue()),
    ]:
        hit, = search(query)
        assert hit['name'] == name
        url = f'{base}/file/{hit["id"]}'
        quote = client.post(url+'/ask', json={'question':query}).raise_for_status().json()
        citation, = quote['citations']
        assert query in citation['text']
        params = {'sha256':quote['source_sha256'], 'attachment':'true'}
        if name.endswith('.zip'):
            params['member'] = citation['archive_member']
        assert client.get(url+'/raw', params=params).raise_for_status().content == contents

    with sqlite3.connect(directory / 'state/storage/folder-workspace/index.sqlite') as index:
        index.execute("UPDATE workspace_scan SET recipe=REPLACE(recipe,'forest.readers.v4:','forest.readers.v3:')")
        index.execute("UPDATE files_fts SET content='' WHERE rowid IN (SELECT id FROM files WHERE ext IN ('zip','eml'))")
    client.post(base + '/reindex').raise_for_status()
    ready()
    assert search('Inspection register')[0]['id'] == kept['id']
    assert search('Quartz interlock')[0]['name'] == '117.eml'
    assert search('Copper diaphragm')[0]['name'] == '713.zip'


def test_folder_reads_local_tar_rar_and_7z_without_extracting_entries(gateway):
    import io
    import struct
    import tarfile
    import zlib

    program = (Path(os.environ['SystemRoot'])/'System32/tar.exe') if os.name == 'nt' else Path('/usr/bin/bsdtar')
    if not program.is_file():
        pytest.skip('Native bsdtar is required for these archive formats')
    client, _, directory = gateway
    root = directory / 'Compressed'
    root.mkdir()
    payload = b'Certified thermal table code VALVE-311.'
    from zipfile import ZipFile
    nested = io.BytesIO()
    with ZipFile(nested, 'w') as archive:
        archive.writestr('draft/pressure.txt', b'Inspection record INNER-681.')
    with tarfile.open(root/'set.tgz', 'w:gz') as archive:
        for path, content in [
            ('./source/note.txt', payload), ('../discard.txt', b'OUTSIDE-12979'),
            ('./source/inside.zip', nested.getvalue()),
        ]:
            member = tarfile.TarInfo(path)
            member.size = len(content)
            archive.addfile(member, io.BytesIO(content))
    payload_rar = b'Client approval code WATER-442.'
    def rar_header(kind, flags, body=b''):
        fields = struct.pack('<BHH', kind, flags, len(body)+7) + body
        return struct.pack('<H', zlib.crc32(fields) & 0xFFFF) + fields
    member = b'folder/report.txt'
    data = struct.pack('<IIBIIBBHI', len(payload_rar), len(payload_rar), 3,
                      zlib.crc32(payload_rar), 0x52610000, 20, 0x30, len(member), 0o100644)
    (root/'set.rar').write_bytes(b'Rar!\x1a\x07\0' + rar_header(0x73, 0, bytes(6))
        + rar_header(0x74, 0x8000, data + member) + payload_rar + rar_header(0x7B, 0))
    payload_seven = b'Specified pump type PUMP-118.'
    (directory/'report.txt').write_bytes(payload_seven)
    subprocess.run([str(program),'--format=7zip','-cf',str(root/'set.7z'),
                    '-C',str(directory),'report.txt'], check=True, capture_output=True)
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=60)
    for query, archive, contents in [('VALVE-311','set.tgz',payload), ('WATER-442','set.rar',payload_rar),
                                      ('PUMP-118','set.7z',payload_seven), ('INNER-681','set.tgz',nested.getvalue())]:
        hit, = client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']
        assert hit['name'] == archive
        path = f'{base}/file/{hit["id"]}'
        quote = client.post(path+'/ask', json={'question':query}).raise_for_status().json()
        assert query in quote['citations'][0]['text']
        downloaded = client.get(path+'/raw', params={
            'member':quote['citations'][0]['archive_member'], 'sha256':quote['source_sha256'],
        }).raise_for_status()
        assert downloaded.content == contents
    assert not client.get(base + '/search', params={'q':'OUTSIDE-12979'}).raise_for_status().json()['hits']
    assert not (directory/'discard.txt').exists()


@pytest.fixture
def folder_pdfium(monkeypatch):
    from tests.pdf_fixtures import pdfium_library

    library = pdfium_library()
    if not library.is_file():
        pytest.skip('Packaged PDFium library required')
    monkeypatch.setenv('LES_NATIVE_PDFIUM', str(library))


def test_folder_registry_overview_builds_from_the_index_without_a_model(folder_pdfium, gateway):
    import csv
    from io import StringIO
    from openpyxl import load_workbook
    from tests.test_light_native_chat_turn import folder_registry_fixture

    client, _, directory = gateway
    root = directory / 'Registry example'
    folder_registry_fixture(root)
    base = '/folders/api'

    def published():
        status = client.get(base + '/status').raise_for_status().json()
        return status if status['phase'] == 'ready' else None

    client.post(base + '/add-root', json={'path':str(root)}).raise_for_status()
    status = wait_for(published, timeout=30)
    overview = client.get(base + '/project-registry').raise_for_status().json()
    assert overview['index_revision'] == status['index_revision']
    assert (overview['row_count'],overview['contributing_files'],overview['invalid_files']) == (21,3,1)
    assert overview['invalid_examples'] == ['099.bin']
    groups = {group['title']:group for group in overview['groups']}
    assert groups['Ведомость листов']['count'] == 19
    assert len(groups['Ведомость листов']['preview'][0]['sources']) == 2
    assert groups['Спецификация']['count'] == 2
    pdf, = groups['Спецификация']['preview'][0]['sources']
    assert pdf['href'].endswith('#page=1')
    assert client.get(pdf['href']).raise_for_status().content == (root / '038.pdf').read_bytes()
    export = client.get(overview['download']).raise_for_status().content
    assert len(list(csv.DictReader(StringIO(export.decode('utf-8-sig')),delimiter=';'))) == 21
    assert client.get(base+'/project-registry', headers={'X-API-Key':'user-fixture'}).status_code == 403

    original = root / '011.xlsx'
    book = load_workbook(original)
    book.active['B2'] = 'Водопровод, уточнение'
    book.save(original)
    assert client.get(overview['download']).status_code == 409
    client.post(base + '/reindex').raise_for_status()
    status = wait_for(published,timeout=30)
    latest = client.get(base + '/project-registry').raise_for_status().json()
    assert latest['index_revision'] == status['index_revision'] != overview['index_revision']
    assert latest['row_count'] == 22
    assert 'Водопровод, уточнение' in client.get(latest['download']).raise_for_status().content.decode('utf-8-sig')


def test_file_topics_persist_and_search_groups_files_with_summary(gateway):
    client, _, directory = gateway
    root = directory/'Registry'
    root.mkdir()
    (root/'01.txt').write_text('Приёмка насосного узла. Подпись контролёра на листе 5.', encoding='utf-8')
    (root/'02.txt').write_text('Проверка датчика. Запись измерений в журнале.', encoding='utf-8')
    originals = {file.name:file.read_bytes() for file in root.iterdir()}
    base = '/folders/api'
    def search(topic=None):
        return client.get(base+'/search',params={} if topic is None else {'manual_topic':topic}).raise_for_status().json()['hits']
    def ready():
        return wait_for(lambda: client.get(base+'/status').json()['phase']=='ready')

    client.post(base+'/add-root',json={'path':str(root)}).raise_for_status()
    ready()
    ids = {file['name']:file['id'] for file in search()}
    for id in ids.values():
        path = f'{base}/file/{id}/topics'
        added = client.post(path,json={'topics':['Архив узла','архив узла','Контроль']}).raise_for_status().json()
        assert added['topics']==['Архив узла','Контроль'] and added['summary']
        assert client.post(path,json={'topics':['Чужая тема']},headers={'X-API-Key':'user-fixture'}).status_code==403
    assert {file['name'] for file in search('архив узла')}==set(originals)
    groups = client.get(base+'/forest').raise_for_status().json()['manual_topics']
    assert {'key':'архив узла','label':'Архив узла','count':2} in groups
    assert client.post(base+'/topics/rename',json={'key':'архив узла','label':'Контроль'}).status_code==409
    renamed = client.post(base+'/topics/rename',json={'key':'архив узла','label':'Новый архив'}).raise_for_status().json()
    assert renamed['count']==2
    assert not search('архив узла')
    assert {file['name'] for file in search('новый архив')}==set(originals)
    client.post(f"{base}/file/{ids['01.txt']}/topics",json={'topics':['Насосы']}).raise_for_status()
    assert {file['name'] for file in search('новый архив')}=={'02.txt'}
    assert {file.name:file.read_bytes() for file in root.iterdir()}==originals

    (root/'01.txt').write_text('Новая редакция записи о запуске насоса.',encoding='utf-8')
    client.post(base+'/reindex').raise_for_status()
    ready()
    [hit] = search('насосы')
    assert hit['id']!=ids['01.txt']
    overview = client.get(base+'/project-registry').raise_for_status().json()
    cards = {card['name']:card['annotations'] for card in overview['files']}
    assert cards['01.txt']['topics']==['Насосы']
    assert 'Новая редакция' in cards['01.txt']['summary']


@pytest.fixture
def forest_mcp_workspace(gateway):
    from openpyxl import Workbook

    client, _, directory = gateway
    kept = directory / 'Документы'
    other = directory / ('Документы архив' if os.name == 'nt' else 'Документы\\архив')
    for root, title in [(kept, 'Монтаж насоса'), (other, 'Архив другой папки')]:
        root.mkdir()
        book = Workbook()
        sheet = book.active
        sheet.title = 'Ведомость листов'
        sheet.append(['Лист', 'Наименование'])
        sheet.append(['МП-712', title])
        for row in range(2, 31):
            sheet.append([f'ТУ-{row}', f'Лист {row}'])
        book.save(root / ('монтаж.xlsx' if root == kept else 'архив.xlsx'))
    (kept / 'приёмка.txt').write_text('Приёмка насоса. Проверено давление.', encoding='utf-8')
    (kept / 'исходник.bin').write_bytes(b'\x00\xff')
    for root in (kept, other):
        client.post('/folders/api/add-root', json={'path':str(root)}).raise_for_status()

    def published():
        status = client.get('/folders/api/status').raise_for_status().json()
        return status if status['phase'] == 'ready' else None

    wait_for(published, timeout=30)
    hit, = client.get('/folders/api/search', params={'q':'приёмка'}).raise_for_status().json()['hits']
    client.post(f"/folders/api/file/{hit['id']}/topics",
                json={'topics':['Пусконаладка','Контроль']}).raise_for_status()
    return client, kept, other, published


def test_forest_mcp_without_connected_folders_does_not_create_an_index(gateway):
    client, _, directory = gateway
    result = client.post('/api/rag/sources/call', json={
        'tool':'list_forest_folders','args':{},
    }).raise_for_status().json()['result']
    assert result == {'folders':[], 'index_revision':None}
    assert not (directory/'state/storage/folder-workspace/index.sqlite').exists()


def test_forest_mcp_scope_registry_continuation_and_file_metadata(forest_mcp_workspace):
    client, kept, other, published = forest_mcp_workspace
    original = (kept/'монтаж.xlsx').read_bytes()

    def call(tool, args, headers=None):
        return client.post('/api/rag/sources/call', json={'tool':tool,'args':args}, headers=headers)

    listing = call('list_forest_folders', {}).raise_for_status().json()
    ids = {folder['name']:folder['folder_id'] for folder in listing['result']['folders']}
    assert set(ids) == {kept.name, other.name}
    assert str(kept.parent) not in json.dumps(listing, ensure_ascii=False)
    selection = {'folder_ids':[ids[kept.name]]}
    archive = {'folder_ids':[ids[other.name]]}
    query = {'q':'МП-712', **selection}
    found = call('search_workspace', query).raise_for_status().json()
    assert set(found['result']) == {'folder','folders'}
    assert {source['doc_name'].split('/')[-1] for source in found['sources']} == {'монтаж.xlsx'}
    assert 'Архив другой папки' not in json.dumps(found, ensure_ascii=False)
    assert found['result']['folder']['passages'][0]['source']['source_sha256'] == hashlib.sha256(original).hexdigest()

    page = call('read_forest_registry', {**selection,'limit':1}).raise_for_status().json()['result']
    revision = page['index_revision']
    assert revision == listing['result']['index_revision'] == found['result']['folder']['index_revision']
    cursor = page['next_cursor']
    assert cursor
    assert call('read_forest_registry', {**archive,'cursor':cursor}).status_code == 403
    files = page['documents']
    while page['next_cursor'] is not None:
        page = call('read_forest_registry', {**selection,'limit':1,
                    'cursor':page['next_cursor']}).raise_for_status().json()['result']
        assert page['index_revision'] == revision
        files.extend(page['documents'])
        assert len(files) <= 3
    files = {file['name'].split('/')[-1]:file for file in files}
    assert set(files) == {'монтаж.xlsx','приёмка.txt','исходник.bin'}
    book = files['монтаж.xlsx']
    assert book['status'] == 'indexed_projection'
    table, = book['project_data']['tables']
    assert len(table['rows']) == 30
    assert table['rows'][-1] == {'cells':['ТУ-30','Лист 30'],
                                 'source':{'sheet':'Ведомость листов','row':31}}
    assert client.get(book['source']['url']).raise_for_status().content == original
    assert files['исходник.bin']['status'] == 'no_project_data'
    assert files['исходник.bin']['project_data'] is None
    all_files = call('read_forest_registry', {}).raise_for_status().json()['result']['documents']
    assert len(all_files) == 4

    identity = {'doc_id':files['приёмка.txt']['doc_id'], 'index_revision':revision}
    metadata = call('read_forest_file_metadata', {**selection,**identity}).raise_for_status().json()['result']
    assert 'Проверено давление' in metadata['summary']
    assert metadata['manual_topics'] == ['Контроль','Пусконаладка']
    assert 'suggested_topic' in metadata
    assert call('read_forest_file_metadata', {**archive,**identity}).status_code == 404
    assert call('read_forest_file_metadata', {'doc_id':identity['doc_id']}).status_code == 422
    assert call('read_forest_registry', {'folder_ids':[]}).status_code == 422
    assert call('read_forest_registry', {'folder_ids':['0'*64]}).status_code == 403
    assert call('search_workspace', {**query,'dataset_id':'fixture'}).status_code == 422
    for tool, args in [('list_forest_folders', {}), ('read_forest_registry', selection),
                       ('read_forest_file_metadata', identity), ('search_workspace', query)]:
        assert call(tool, args, {'X-API-Key':'user-fixture'}).status_code == 403
        assert call(tool, args, {'Origin':'https://example.invalid'}).status_code == 403

    (kept/'приёмка.txt').write_text('Новая редакция протокола приёмки.', encoding='utf-8')
    assert call('read_forest_file_metadata', identity).status_code == 409
    latest = call('read_forest_registry', selection).raise_for_status().json()['result']['documents']
    changed, = [file for file in latest if file['doc_id'] == identity['doc_id']]
    assert changed['status'] == 'FOLDER_SOURCE_CHANGED'
    assert changed['project_data'] is None and changed['source'] is None

    client.post('/folders/api/reindex').raise_for_status()
    assert wait_for(published, timeout=30)['index_revision'] != revision
    assert call('read_forest_registry', {**selection,'cursor':cursor}).status_code == 409
    assert call('read_forest_file_metadata', identity).status_code == 409
    assert (kept/'монтаж.xlsx').read_bytes() == original


def test_forest_registry_over_native_stdio(forest_mcp_workspace, tmp_path):
    import asyncio
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client

    binary = os.getenv('LES_TEST_NATIVE_RUNTIME')
    if not binary:
        pytest.skip('Build the Rust runtime to verify the native MCP transport')
    client, kept, _, _ = forest_mcp_workspace
    state = tmp_path / 'stdio fixture'
    state.mkdir()
    (state/'launcher-status.json').write_text(json.dumps({
        'schema':'les.light-launcher.v1', 'phase':'ready', 'instance_id':'fixture',
        'api_url':str(client.base_url).rstrip('/'),
    }), encoding='utf-8')
    params = StdioServerParameters(command=binary, args=['--cli','mcp'], env={
        **os.environ, 'LES_LIGHT_STATE':str(state), 'LES_LIGHT_MCP_API_KEY':'approved-fixture',
    })

    async def verify():
        async with stdio_client(params) as (read, write):
            async with ClientSession(read, write) as session:
                await session.initialize()
                tools = {tool.name:tool for tool in (await session.list_tools()).tools}
                for name in ('list_forest_folders','read_forest_registry','read_forest_file_metadata','search_workspace'):
                    flags = tools[name].annotations
                    assert flags.readOnlyHint and not flags.destructiveHint and not flags.openWorldHint

                async def fetch(name, args=None):
                    result = await session.call_tool(name, args)
                    assert not result.isError, result.content
                    return result.structuredContent['result']

                folders = (await fetch('list_forest_folders'))['folders']
                folder_id, = [folder['folder_id'] for folder in folders if folder['name'] == kept.name]
                selection = {'folder_ids':[folder_id]}
                page = await fetch('read_forest_registry', selection)
                assert page['next_cursor'] is None and len(page['documents']) == 3
                file, = [file for file in page['documents'] if file['name'].endswith('приёмка.txt')]
                metadata = await fetch('read_forest_file_metadata', {
                    **selection, 'doc_id':file['doc_id'], 'index_revision':page['index_revision'],
                })
                assert metadata['manual_topics'] == ['Контроль','Пусконаладка']
                hits = await fetch('search_workspace', {**selection,'q':'МП-712'})
                assert hits['folder']['total'] == 1
                refused = await session.call_tool('read_forest_registry', {'folder_ids':['0'*64]})
                assert refused.isError and 'TOOL_SCOPE_VIOLATION' in refused.content[0].text

    asyncio.run(asyncio.wait_for(verify(), timeout=20))


def test_folder_index_saves_project_data_with_pdf_pages_and_table_rows(folder_pdfium, gateway):
    from docx import Document
    from openpyxl import Workbook
    from tests.pdf_fixtures import write_pdf
    from tests.test_light_native_pdf_layout import grid

    client, _, directory = gateway
    root = directory / 'Project fixture'
    root.mkdir()
    pdf = write_pdf(root / 'drawings.pdf', [
        b'BT /F1 11 Tf 20 270 Td (Project address: 12 Test Road) Tj 0 -18 Td (Sheet number: FP-02) Tj ET',
        b'BT /F1 11 Tf 20 270 Td (Sheet title: Pump room section) Tj ET',
    ])
    grid(root / 'equipment.pdf')
    grid(root / 'equipment-rotated.pdf', rotate=True)
    word = Document()
    word.add_paragraph('Адрес: абонентский адрес')
    word.add_paragraph('Наименование объекта: Контрольная модель')
    word.add_heading('Экспликация помещений', 2)
    table = word.add_table(rows=2, cols=3)
    for row, values in zip(table.rows, [('№ помещения', 'Наименование помещения', 'Площадь, м²'),
                                        ('101', 'Тамбур', '12,5')]):
        for cell, value in zip(row.cells, values):
            cell.text = value
    word.save(root / 'rooms.docx')
    book = Workbook()
    book.remove(book.active)
    specs = [
        ('Состав проекта', ['Раздел', 'Шифр', 'Наименование'], ['АР', 'К-17', 'Архитектурные решения']),
        ('Ведомость листов', ['Лист', 'Наименование'], ['ОВ-01', 'План вентиляции']),
        ('Спецификация', ['Наименование', 'Количество', 'Ед. изм.'], ['Клапан', 0, 'шт.']),
        ('Расчёт расхода', ['Помещение', 'Расчётный расход, м³/ч'], ['Тамбур', '=11+12']),
    ]
    for title, headers, values in specs:
        sheet = book.create_sheet(title)
        sheet.append(headers)
        sheet.append(values)
    book.save(root / 'register.xlsx')
    (root / 'specification.csv').write_text('Наименование;Количество;Ед. изм.\nДатчик;0;шт.\n', encoding='utf-8')
    (root / 'notes.txt').write_text('Шифр проекта: П-12\n', encoding='utf-8')

    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=20)
    ids = {file['name']:file['id'] for file in client.get(base + '/search').raise_for_status().json()['hits']}

    def project(name):
        return client.get(f'{base}/file/{ids[name]}').raise_for_status().json()['project_data']

    drawing = project(pdf.name)
    assert drawing['source_sha256'] == hashlib.sha256(pdf.read_bytes()).hexdigest()
    assert [(field['kind'],field['value'],field['source']['page']) for field in drawing['fields']] == [
        ('project_address','12 Test Road',1), ('sheet_number','FP-02',1),
        ('sheet_title','Pump room section',2),
    ]
    table = project('equipment.pdf')['tables'][0]
    assert table['kind'] == 'specification'
    assert table['rows'][0] == {'source':{'page':1,'row':2}, 'cells':['1','Alpha item','pcs','17.25']}
    rotated = project('equipment-rotated.pdf')['tables'][0]
    assert rotated['rows'] == table['rows']
    rooms = project('rooms.docx')
    assert [field['kind'] for field in rooms['fields']] == ['project_name']
    assert rooms['tables'][0]['kind'] == 'room_schedule'
    assert rooms['tables'][0]['rows'][0]['cells'] == ['101','Тамбур','12,5']
    workbook = project('register.xlsx')
    assert [table['kind'] for table in workbook['tables']] == [
        'project_contents', 'sheet_register', 'specification', 'calculation_table',
    ]
    assert workbook['tables'][1]['rows'][0] == {
        'source':{'sheet':'Ведомость листов','row':2}, 'cells':['ОВ-01','План вентиляции'],
    }
    assert workbook['tables'][2]['rows'][0]['cells'][1] == 0
    assert workbook['tables'][3]['rows'][0]['cells'][1] == {'formula_cache':'missing'}
    csv = project('specification.csv')['tables'][0]
    assert csv['kind'] == 'specification'
    assert csv['rows'][0]['cells'] == ['Датчик', '0', 'шт.']
    assert project('notes.txt')['fields'][0]['value'] == 'П-12'
    for query, file in [('Pump room section', pdf.name), ('Тамбур', 'rooms.docx'),
                        ('Клапан', 'register.xlsx'), ('Датчик', 'specification.csv')]:
        hits = client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']
        assert file in {hit['name'] for hit in hits}

    pdf.unlink()
    assert project(pdf.name) == drawing
    assert client.get(f'{base}/file/{ids[pdf.name]}/project-data').raise_for_status().json() == drawing

    write_pdf(pdf, [b'BT /F1 11 Tf 20 270 Td (Project address: 14 Test Road) Tj ET'])
    client.post(base + '/reindex').raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=20)
    ids = {file['name']:file['id'] for file in client.get(base + '/search').raise_for_status().json()['hits']}
    assert project(pdf.name)['fields'][0]['value'] == '14 Test Road'


@pytest.mark.skipif(os.name == 'nt', reason='POSIX OCR fixture')
def test_folder_index_runs_local_ocr_on_pdf_scans(folder_pdfium, monkeypatch, tmp_path, request):
    from tests.pdf_fixtures import write_pdf

    helper = tmp_path / 'fixture-ocr'
    helper.write_text("#!/bin/sh\nprintf '%s\\n' 'Project code: CONTROL-42' 'Raster source Airway'\n", encoding='utf-8')
    helper.chmod(0o755)
    monkeypatch.setenv('LES_RUNTIME_HOME', str(tmp_path))
    monkeypatch.setenv('LES_STATE_ROOT', str(tmp_path / 'state'))
    monkeypatch.setenv('RAG_OCR_BACKEND', 'tesseract')
    monkeypatch.setenv('RAG_OCR_TESSERACT_BIN', str(helper))
    client, _, directory = request.getfixturevalue('gateway')
    root = directory / 'PDF audit'
    root.mkdir()
    write_pdf(root / 'scan.pdf', ['Native text for the cover page', None])
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=20)
    hit, = client.get(base + '/search', params={'q':'Airway'}).raise_for_status().json()['hits']
    detail = client.get(f'{base}/file/{hit["id"]}').raise_for_status().json()
    assert detail['file']['text_status'] == 'ocr'
    assert 'Native text for the cover page' in detail['text_preview']
    field, = detail['project_data']['fields']
    assert (field['value'], field['source']['page']) == ('CONTROL-42', 2)


def test_folder_search_adds_content_matches_after_exact_designations(gateway):
    client, _, directory = gateway
    root = directory / 'Messy archive'
    root.mkdir()
    (root / '123.txt').write_text('Предельный расход воздуха системы В1 составляет 165.', encoding='utf-8')
    (root / '456.txt').write_text('В1. Паспорт вентилятора указывает напор 209.', encoding='utf-8')
    (root / 'расход воздуха В10.txt').write_text('Расход воздуха системы В10 составляет 275.', encoding='utf-8')
    (root / 'переслали черновик.txt').write_text('В этой версии оставлена только обложка.', encoding='utf-8')
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready')

    def search(question):
        return client.get(base + '/search', params={'q':question}).raise_for_status().json()['hits']

    literal = search('расход воздуха В1')
    assert literal[0]['name'] == '123.txt'
    assert literal[0]['match_kind'] in {'exact', 'hybrid'}
    assert not any(hit['match_kind'] != 'semantic' and 'В10' in hit['name'] for hit in literal)
    combined = search('где расход воздуха и напор вентилятора В1')
    assert {hit['name'] for hit in combined if hit['match_kind'] == 'partial'} == {'123.txt', '456.txt'}
    hit = next(hit for hit in combined if hit['name'] == '123.txt')
    quote = client.post(f'{base}/file/{hit["id"]}/ask', json={'question':'расход воздуха В1'}).raise_for_status().json()
    assert any('165' in citation['text'] for citation in quote['citations'])


def test_folder_search_recovers_russian_word_forms_and_quotes_original(gateway):
    client, _, directory = gateway
    root = directory / 'Word forms'
    root.mkdir()
    (root / '034.txt').write_text('Клапаны вентиляции рассчитаны на давление 617 Па.', encoding='utf-8')
    (root / '035.txt').write_text('Обмеры и обходы выполнены по плану.', encoding='utf-8')
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready')
    question = 'Что предусмотрено клапанами?'
    hits = client.get(base + '/search', params={'q':question}).raise_for_status().json()['hits']
    assert hits[0]['name'] == '034.txt' and hits[0]['match_kind'] == 'partial'
    reply = client.post(f'{base}/file/{hits[0]["id"]}/ask', json={'question':question}).raise_for_status().json()
    assert any('Клапаны вентиляции' in citation['text'] for citation in reply['citations'])


def test_folder_search_reads_publications_and_preserves_section_addresses(gateway):
    from zipfile import ZipFile
    from tests.test_light_native_format_conversion import deck

    client, _, directory = gateway
    root = directory / 'Formats'
    root.mkdir()
    with ZipFile(root / '300.epub', 'w') as package:
        package.writestr('mimetype', 'application/epub+zip')
        package.writestr('META-INF/container.xml', '<container><rootfiles><rootfile full-path="OPS/book.opf"/></rootfiles></container>')
        package.writestr('OPS/book.opf', '''<package><manifest>
            <item id="a" href="Section%20A.xhtml" media-type="application/xhtml+xml"/>
            <item id="b" href="SectionB.xhtml" media-type="application/xhtml+xml"/>
            <item id="external" href="https://example.invalid/never-fetch.xhtml" media-type="application/xhtml+xml"/>
            </manifest><spine><itemref idref="b"/><itemref idref="external"/><itemref idref="a"/></spine></package>''')
        package.writestr('OPS/Section A.xhtml', '<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.1//EN" "http://www.w3.org/TR/xhtml11/DTD/xhtml11.dtd"><html><body><h1>Проверка насоса</h1><p>Предел <em>подачи</em> РН-918 &mdash; 23.</p></body></html>')
        package.writestr('OPS/SectionB.xhtml', '<html><body><h1>Порядок испытаний</h1><p>Первый раздел в порядке чтения.</p><script>Script-only 9312</script></body></html>')
    (root / '301.fb2').write_text('''<?xml version="1.0" encoding="windows-1251"?>
        <FictionBook><body><section id="evidence"><title><p>Отчёт</p></title>
        <p>Порог освещённости БФ-341 равен 540.</p></section></body></FictionBook>''', encoding='cp1251')
    with ZipFile(root / '302.odt', 'w') as package:
        package.writestr('mimetype', 'application/vnd.oasis.opendocument.text')
        package.writestr('content.xml', '''<office:document-content xmlns:office="o" xmlns:text="t">
            <office:body><office:text><text:p>Сечения трубы ВТ-628 сверены.</text:p>
            <office:annotation><text:p>Скрытая пометка ПР-971</text:p></office:annotation></office:text></office:body></office:document-content>''')
    with ZipFile(root / '303.odp', 'w') as package:
        package.writestr('mimetype', 'application/vnd.oasis.opendocument.presentation')
        package.writestr('content.xml', '''<office:document-content xmlns:office="o" xmlns:text="t" xmlns:draw="d">
            <office:body><office:presentation><draw:page draw:name="Введение"><text:p>Обложка</text:p></draw:page>
            <draw:page draw:name="Давление"><text:p>Клапан КШ-053 принимает 61 кПа.</text:p></draw:page>
            </office:presentation></office:body></office:document-content>''')
    presentation = deck(root / '304.pptx', order=('r10',))
    with ZipFile(presentation, 'a') as package:
        package.writestr('ppt/slides/_rels/slide10.xml.rels', '<Relationships><Relationship Id="note" Type="x/notesSlide" Target="../notesSlides/notesSlide1.xml"/></Relationships>')
        package.writestr('ppt/notesSlides/notesSlide1.xml', '<a:notes xmlns:a="a"><a:p><a:t>Маркер КС-518 из заметок</a:t></a:p></a:notes>')
    (root / '305.html').write_text('''<html><title>Страница проекта</title><body><main>
        <p>Резервная панель ЭЛ-620 подготовлена.</p><script>Script-only 9763</script>
        </main></body></html>''', encoding='utf-8')
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=60)

    def search(query):
        return client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']

    for query, file, address in [
        ('РН-918', '300.epub', 'OPS/Section A.xhtml'),
        ('БФ-341', '301.fb2', '#evidence'),
        ('ВТ-628', '302.odt', 'content.xml'),
        ('КШ-053', '303.odp', 'content.xml#slide=2'),
        ('КС-518', '304.pptx', 'ppt/slides/slide10.xml'),
        ('ЭЛ-620', '305.html', 'body'),
    ]:
        matches = [hit for hit in search(query) if hit['name'] == file]
        hit, = matches
        reply = client.post(f'{base}/file/{hit["id"]}/ask', json={'question':query}).raise_for_status().json()
        original = (root / file).read_bytes()
        assert reply['source_sha256'] == hashlib.sha256(original).hexdigest()
        assert reply['citations'][0]['section_address'] == address
        assert query in reply['citations'][0]['text']
        raw = f'{base}/file/{hit["id"]}/raw'
        params = {'sha256':reply['source_sha256'], 'attachment':'true'}
        download = client.get(raw, params=params).raise_for_status()
        assert download.content == original
        assert download.headers['content-type'] == 'application/octet-stream'
        assert download.headers['content-disposition'].startswith("attachment; filename*=UTF-8''")
        if file.endswith('.epub'):
            assert reply['citations'][0]['locator'] == 'Проверка насоса'
            assert 'Разделов пропущено: 1' in reply['coverage_note']
            preview = client.get(f'{base}/file/{hit["id"]}').raise_for_status().json()['text_preview']
            assert preview.index('Порядок испытаний') < preview.index('Проверка насоса')
            (root / file).write_bytes(original + b'new revision')
            assert client.get(raw, params=params).status_code == 409
    assert not search('Script-only 9312')
    assert not search('Script-only 9763')
    assert not search('Скрытая пометка ПР-971')


def test_semantic_folder_action_requires_a_local_assignment_without_changing_normal_search(gateway):
    client, _, directory = gateway
    root = directory / 'Semantic'
    root.mkdir()
    (root / 'source.txt').write_text('Проектный допуск 42 мм.', encoding='utf-8')
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready')
    response = client.post(base + '/search/semantic', params={'q':'допуск'})
    assert response.status_code == 422 and 'Назначьте локальную модель' in response.text
    normal = client.get(base + '/search', params={'q':'допуск'}).raise_for_status().json()
    assert normal['hits'][0]['name'] == 'source.txt'


def test_folder_indexes_zip_members_and_downloads_only_the_verified_original(folder_pdfium, gateway):
    from docx import Document
    from io import BytesIO
    from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo
    from tests.pdf_fixtures import write_pdf

    client, _, directory = gateway
    root = directory / 'Archive files'
    root.mkdir()
    saved_doc = BytesIO()
    word = Document()
    word.add_paragraph('Valve routing confirmation 932 Pascal.')
    word.save(saved_doc)
    pdf = write_pdf(directory / 'embedded.pdf', ['Discharge table allowance 924 Pascal.'])
    book = BytesIO()
    with ZipFile(book, 'w') as package:
        package.writestr('mimetype', 'application/epub+zip')
        package.writestr('META-INF/container.xml', '<container><rootfiles><rootfile full-path="book.opf"/></rootfiles></container>')
        package.writestr('book.opf', '<package><manifest><item id="a" href="a.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="a"/></spine></package>')
        package.writestr('a.xhtml', '<html><body><p>Уставка реле МТ-719 составляет 24 вольта.</p></body></html>')
    original = root / 'folder-001.zip'
    record = 'Инженерный отчёт. Компенсатор допускает перемещение 834 мм.'.encode()
    with ZipFile(original, 'w', compression=ZIP_DEFLATED) as archive:
        archive.writestr('sections/Примечание.txt', record)
        archive.writestr('drawings/Описание.docx', saved_doc.getvalue())
        archive.writestr('drawings/Лист.pdf', pdf.read_bytes())
        archive.writestr('../outside.txt', 'Forbidden escape 92874')
        symlink = ZipInfo('linked.txt')
        symlink.create_system = 3
        symlink.external_attr = 0o120777 << 16
        archive.writestr(symlink, 'sections/Примечание.txt')
        archive.writestr('tools/runner.exe', b'Executable payload')
        archive.writestr('records/Обучение.epub', book.getvalue())
    sha = hashlib.sha256(original.read_bytes()).hexdigest()
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=60)
    for query, locator in [
        ('компенсатор допускает перемещение 834', 'sections/Примечание.txt'),
        ('valve routing confirmation 932', 'drawings/Описание.docx'),
        ('discharge table allowance 924', 'drawings/Лист.pdf'),
        ('уставка реле МТ-719', 'records/Обучение.epub'),
    ]:
        hit, = client.get(base + '/search', params={'q':query}).raise_for_status().json()['hits']
        assert hit['name'] == original.name
        reply = client.post(f'{base}/file/{hit["id"]}/ask', json={'question':query}).raise_for_status().json()
        assert reply['source_sha256'] == sha and reply['citations'][0]['locator'].endswith(locator)
    endpoint = f'{base}/file/{hit["id"]}'
    detail = client.get(endpoint).raise_for_status().json()
    assert detail['archive_read']['indexed_names'] == 5
    assert detail['archive_read']['indexed_texts'] == 4
    assert detail['archive_read']['skipped'] == 3
    assert not list((directory / 'state/storage/folder-workspace/index.archive-tmp').glob('zip-*'))
    assert client.get(base + '/search', params={'q':'Forbidden escape 92874'}).raise_for_status().json()['hits'] == []
    downloaded = client.get(endpoint + '/raw', params={'member':0, 'sha256':sha}).raise_for_status()
    assert downloaded.content == record
    assert downloaded.headers['content-disposition'].startswith("attachment; filename*=UTF-8''")
    assert client.get(endpoint + '/raw', params={'member':3, 'sha256':sha}).status_code == 422
    assert client.get(endpoint + '/raw', params={'member':4, 'sha256':sha}).status_code == 422
    assert not (directory / 'outside.txt').exists()
    with ZipFile(original, 'w') as archive:
        archive.writestr('sections/Примечание.txt', 'Revised contents')
    assert client.get(endpoint + '/raw', params={'member':0, 'sha256':sha}).status_code == 409


def test_folder_reads_a_zip64_within_existing_archive_budgets(gateway, monkeypatch):
    import zipfile

    client, _, directory = gateway
    root = directory / 'ZIP64'
    root.mkdir()
    original = root / 'archive.zip'
    payload = 'Пробный проход клапана МД-286 завершён.'.encode()
    with monkeypatch.context() as zip_fixture:
        zip_fixture.setattr(zipfile, 'ZIP64_LIMIT', 1)
        with zipfile.ZipFile(original, 'w', compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr('stage/result.txt', payload)
    contents = original.read_bytes()
    marker = contents.rindex(b'PK\x06\x06')
    oversized = bytearray(contents)
    oversized[marker + 24:marker + 40] = (1 << 60).to_bytes(8, 'little') * 2
    (root / 'over-budget.zip').write_bytes(oversized)

    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=60)
    hit, = client.get(base + '/search', params={'q':'МД-286'}).raise_for_status().json()['hits']
    assert hit['name'] == original.name
    endpoint = f'{base}/file/{hit["id"]}'
    quote = client.post(endpoint + '/ask', json={'question':'МД-286'}).raise_for_status().json()
    assert quote['citations'][0]['archive_member'] == 0
    sha = hashlib.sha256(contents).hexdigest()
    assert quote['source_sha256'] == sha
    assert client.get(endpoint + '/raw', params={'member':0, 'sha256':sha}).raise_for_status().content == payload


@pytest.mark.skipif(os.name == 'nt', reason='POSIX OCR fixture')
def test_folder_index_continues_pdf_ocr_and_opens_the_verified_late_page(folder_pdfium, monkeypatch, tmp_path, request):
    import sys
    from tests.pdf_fixtures import write_pdf

    helper = tmp_path / 'fixture-ocr'
    calls = tmp_path / 'ocr-calls.txt'
    helper.write_text(f'''#!{sys.executable}
from pathlib import Path
import sys
from PIL import Image
with Image.open(sys.argv[1]) as page:
    r, g, b = page.convert("RGB").getpixel((page.width // 2, page.height // 2))
with open({str(calls)!r}, "a") as log:
    log.write("page\\n")
print("Project code: CONTROL-88\\nRaster duct allowance 721" if r > 200 and g < 80 else "Scanned archive cover")
''', encoding='utf-8')
    helper.chmod(0o755)
    monkeypatch.setenv('LES_RUNTIME_HOME', str(tmp_path))
    monkeypatch.setenv('LES_STATE_ROOT', str(tmp_path / 'state'))
    monkeypatch.setenv('RAG_OCR_BACKEND', 'tesseract')
    monkeypatch.setenv('RAG_OCR_TESSERACT_BIN', str(helper))
    monkeypatch.setenv('RAG_OCR_DPI', '72')
    client, _, directory = request.getfixturevalue('gateway')
    root = directory / 'PDF audit'
    root.mkdir()
    pdf = write_pdf(root / '000247.pdf', ['Native cover title', *([None] * 24),
        b'1 0 0 rg 0 0 300 300 re f', 'Native appendix title'])
    base = '/folders/api'
    client.post(base + '/switch-root', json={'path':str(root)}).raise_for_status()
    wait_for(lambda: client.get(base + '/status').json().get('phase') == 'ready', timeout=60)

    hit, = client.get(base + '/search', params={'q':'Raster duct allowance 721'}).raise_for_status().json()['hits']
    detail = client.get(f'{base}/file/{hit["id"]}').raise_for_status().json()
    assert detail['pdf_read']['recognized_pages'] == 25
    assert detail['pdf_read']['deferred_pages'] == 0
    assert any(field['value'] == 'CONTROL-88' and field['source']['page'] == 26
        for field in detail['project_data']['fields'])
    before = len(calls.read_text().splitlines())
    quote = client.post(f'{base}/file/{hit["id"]}/ask', json={'question':'Raster duct allowance 721'}).raise_for_status().json()
    assert [(citation['page'], citation['locator']) for citation in quote['citations']] == [(26, 'Страница PDF 26')]
    assert len(calls.read_text().splitlines()) == before + 1
    raw = f'{base}/file/{hit["id"]}/raw'
    expected = hashlib.sha256(pdf.read_bytes()).hexdigest()
    assert quote['source_sha256'] == expected
    assert client.get(raw, params={'sha256':expected}).raise_for_status().content == pdf.read_bytes()
    write_pdf(pdf, ['Revised PDF contents'])
    assert client.get(raw, params={'sha256':expected}).status_code == 409


def test_folder_search_reads_late_pdf_pages_with_no_qdrant(folder_pdfium, gateway):
    from tests.pdf_fixtures import write_pdf

    client, _, directory = gateway
    folder = directory/'Test drawings'
    folder.mkdir()
    pdf = folder/'Large dossier.pdf'
    # Keep more than 1 MiB of searchable text before the last page.
    prefix = 'Technical reference sheet ' * 8
    page = '\n'.join(f'BT /F1 8 Tf 20 {1400-line*15} Td ({prefix}) Tj ET'
                     for line in range(84)).encode('ascii')
    pages = [page] * 68
    # A large binary stream must not exclude a PDF with a small text layer.
    write_pdf(pdf, [*pages, 'Unique annex value 429.'], page_size=(1800,1500),
              padding_bytes=31*1024*1024)
    assert pdf.stat().st_size > 30 * 1024 * 1024
    client.get('/folders/api/status').raise_for_status()
    client.post('/folders/api/switch-root', json={'path':str(folder)}).raise_for_status()
    wait_for(lambda: client.get('/folders/api/status').json()['phase'] == 'ready', timeout=60)
    hits = client.get('/folders/api/search', params={'q':'unique annex value'}).raise_for_status().json()['hits']
    assert [hit['name'] for hit in hits] == [pdf.name]
    reply = client.post(f"/folders/api/file/{hits[0]['id']}/ask", json={'question':'unique annex value'})
    assert any('429' in quote['text'] for quote in reply.raise_for_status().json()['citations'])


def test_folder_search_reads_xlsm_and_xlsx_with_xls_extension(gateway):
    from openpyxl import Workbook

    client, _, directory = gateway
    folder = directory/'Test workbooks'
    folder.mkdir()
    workbooks = {
        'Legacy extension.xls': 'unique junction capacity 327',
        'Macro workbook.xlsm': 'unique corridor width 619',
    }
    for name, value in workbooks.items():
        workbook = Workbook()
        workbook.active['A1'] = value
        workbook.save(folder/name)
    client.get('/folders/api/status').raise_for_status()
    client.post('/folders/api/switch-root', json={'path':str(folder)}).raise_for_status()
    wait_for(lambda: client.get('/folders/api/status').json()['phase'] == 'ready')
    for name, value in workbooks.items():
        hits = client.get('/folders/api/search', params={'q':value}).raise_for_status().json()['hits']
        assert [hit['name'] for hit in hits] == [name]
        reply = client.post(f"/folders/api/file/{hits[0]['id']}/ask", json={'question':value})
        assert any(value in quote['text'] for quote in reply.raise_for_status().json()['citations'])


@pytest.mark.skipif(os.name != 'nt', reason='Windows compound document reader required')
def test_folder_search_reads_legacy_word(gateway):
    from tests.test_light_native_document import _doc_fixture

    client, _, directory = gateway
    folder = directory/'Test legacy Word'
    folder.mkdir()
    _doc_fixture(folder/'Legacy report.doc')
    client.get('/folders/api/status').raise_for_status()
    client.post('/folders/api/switch-root', json={'path':str(folder)}).raise_for_status()
    wait_for(lambda: client.get('/folders/api/status').json()['phase'] == 'ready', timeout=60)
    hits = client.get('/folders/api/search', params={'q':'результат'}).raise_for_status().json()['hits']
    assert [hit['name'] for hit in hits] == ['Legacy report.doc']
    assert 'Результат' in hits[0]['snippet']
