"""Click through the native folder workspace, indexed catalog and chat on synthetic data."""
import argparse
import base64
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
from urllib.request import Request, urlopen
from urllib.error import URLError

from browser_journey import wait_for, with_browser


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--api', required=True, type=Path)
    parser.add_argument('--chrome', required=True, type=Path)
    parser.add_argument('--frontend', required=True, type=Path)
    parser.add_argument('--screenshots', type=Path, help='Save PNGs of the synthetic workspace.')
    args = parser.parse_args()
    if args.screenshots:
        args.screenshots.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='les-native-browser-') as name:
        base = Path(name)
        state = base / 'state'
        state.mkdir()
        (state / '.env').write_text('TRUSTED_NETWORKS=127.0.0.1/32\nTRUSTED_NETWORK_ROLE=admin\n')
        root = base / 'Документы'
        root.mkdir()
        original = root / 'Проверка давления.txt'
        original.write_text('Адрес объекта: Тестовая улица, 12\nДавление 17 Па.', encoding='utf-8')
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        origin = f'http://127.0.0.1:{port}'
        env = {**os.environ, 'LES_ENV_PATH':str(state / '.env')}
        with subprocess.Popen([args.api.resolve(), '--listen', f'127.0.0.1:{port}',
                               '--state', state, '--database', state / 'meta.sqlite',
                               '--frontend-assets', args.frontend.resolve()], env=env) as process:
            try:
                def alive():
                    try:
                        with urlopen(origin + '/api/light/instance', timeout=1) as r:
                            return r.status == 200
                    except URLError:
                        return False
                wait_for(alive)
                with urlopen(origin + '/api/light/library') as response:
                    assert json.load(response)['datasets'] == []
                request = Request(origin + '/api/rag/datasets', data=b'{"name":"Fixture"}',
                                  headers={'Content-Type':'application/json'})
                with urlopen(request) as response:
                    dataset = json.load(response)['id']
                with sqlite3.connect(state / 'meta.sqlite') as db:
                    db.execute("INSERT INTO documents(id,dataset_id,file_name,status) VALUES(?,?,?,?)",
                               ('fixture-doc', dataset, 'давление-проект.txt', 'PENDING'))

                def journey(command, evaluate, click):
                    def capture(name):
                        if args.screenshots:
                            data = command('Page.captureScreenshot', format='png')['data']
                            (args.screenshots / name).write_bytes(base64.b64decode(data))
                    def visible(expression):
                        try:
                            return wait_for(lambda: evaluate(expression))
                        except TimeoutError:
                            raise AssertionError((expression, evaluate('document.body.innerText.slice(-1600)')))
                    command('Page.navigate', url=origin + '/folders/')
                    visible("!!document.querySelector('.native-folder')")
                    click('add-folder-btn')
                    visible("document.querySelector('#folder-dialog').open")
                    evaluate("document.querySelector('#folder-path').value = " + json.dumps(str(root)))
                    evaluate("document.querySelector('#folder-form').requestSubmit()")
                    visible("document.querySelector('#table-body')?.textContent.includes('Проверка давления')")
                    click('source-index')
                    visible("document.querySelector('#lab-mode')?.value === 'documents'")
                    visible("!document.querySelector('#index-availability').hidden")
                    evaluate("document.querySelector('#search-input').value='давление'")
                    click('lab-submit')
                    visible("document.querySelector('#lab-results h2')?.textContent === 'давление-проект.txt'")
                    assert evaluate("document.querySelector('#lab-results a[href*=document]').search.includes('fixture-doc')")
                    capture('indexed-search.png')
                    click('source-folder')
                    visible("document.querySelector('#table-body')?.textContent.includes('Проверка давления')")
                    evaluate("document.querySelector('#table-body tr[data-id]').click()")
                    visible("document.querySelector('#insp-name')?.textContent === 'Проверка давления.txt'")
                    visible("document.querySelector('#insp-project-result').textContent.includes('Тестовая улица, 12')")
                    assert evaluate("!document.querySelector('#insp-project-read')")
                    original.write_text('Давление 29 Па.', encoding='utf-8')
                    evaluate("document.querySelector('#insp-ask-input').value='давление'")
                    click('insp-ask-submit')
                    visible("document.querySelector('#insp-ask-result').textContent.includes('29 Па')")
                    visible("document.querySelector('#insp-ask-result').textContent.includes('Оригинал изменился')")
                    capture('folder-document.png')
                    click('insp-ask-chat')
                    visible("document.querySelector('.attachment')?.textContent.includes('Проверка давления.txt')")
                    assert evaluate("location.pathname === '/app/'")
                    command('Page.navigate', url=origin + '/folders/')
                    visible("!!document.querySelector('#table-body tr[data-id]')")
                    old_id = evaluate("document.querySelector('#table-body tr[data-id]').dataset.id")
                    evaluate("document.querySelector('#table-body tr[data-id]').click()")
                    visible("document.querySelector('#insp-project-result').textContent.includes('Тестовая улица, 12')")
                    original.write_text('Адрес объекта: Тестовая улица, 14\nДавление 29 Па.', encoding='utf-8')
                    click('status-pill')
                    click('index-reindex')
                    visible("document.querySelector('#inspector').classList.contains('hidden')")
                    visible(f"!!document.querySelector('#table-body tr[data-id]:not([data-id=\"{old_id}\"])')")
                    evaluate("document.querySelector('#table-body tr[data-id]').click()")
                    visible("document.querySelector('#insp-project-result').textContent.includes('Тестовая улица, 14')")
                    command('Emulation.setDeviceMetricsOverride', width=390, height=844,
                            deviceScaleFactor=1, mobile=True)
                    command('Page.navigate', url=origin + '/folders/')
                    visible("!!document.querySelector('.native-folder')")
                    click('mobile-nav-btn')
                    click('source-index')
                    assert evaluate("document.documentElement.scrollWidth <= innerWidth")
                with_browser(args.chrome, base, journey)
                print('Folder selection, indexed project data and reindex, shared search, citation, chat attachment and mobile navigation passed.')
            finally:
                process.terminate()


if __name__ == '__main__':
    main()
