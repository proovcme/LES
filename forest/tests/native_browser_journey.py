"""Click through the native folder workspace, indexed catalog and chat on synthetic data."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import tempfile
from urllib.request import Request, urlopen
from urllib.error import URLError
from zipfile import ZIP_DEFLATED, ZipFile

from browser_journey import wait_for, with_browser


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--api', required=True, type=Path)
    parser.add_argument('--chrome', required=True, type=Path)
    parser.add_argument('--frontend', required=True, type=Path)
    parser.add_argument('--pdfium', type=Path, help='Also verify search and citation links for a PDF.')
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
        zip_root = base / 'ZIP'
        zip_root.mkdir()
        zip_file = zip_root / '000247.zip'
        attached = b'Duct reinforcement allowance 718 Pascal.'
        with ZipFile(zip_file, 'w', compression=ZIP_DEFLATED) as archive:
            archive.writestr('folder/member-0003.txt', attached)
        epub = zip_root / '000248.epub'
        with ZipFile(epub, 'w', compression=ZIP_DEFLATED) as package:
            package.writestr('mimetype', 'application/epub+zip')
            package.writestr('META-INF/container.xml', '<container><rootfiles><rootfile full-path="book.opf"/></rootfiles></container>')
            package.writestr('book.opf', '<package><manifest><item id="a" href="a.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="a"/></spine></package>')
            package.writestr('a.xhtml', '<html><body><h1>Проверка реле</h1><p>Дежурный порог МТ-719 составляет 24 вольта.</p></body></html>')
        (zip_root / '000249.txt').write_text('Паспорт контрольный. Второй участник подбора.', encoding='utf-8')
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        origin = f'http://127.0.0.1:{port}'
        env = {**os.environ, 'LES_ENV_PATH':str(state / '.env')}
        if args.pdfium:
            from tests.pdf_fixtures import write_pdf
            env['LES_NATIVE_PDFIUM'] = str(args.pdfium.resolve())
            pdf_root = base / 'PDF'
            pdf_root.mkdir()
            pdf = write_pdf(pdf_root / '000247.pdf', ['Archive cover', 'Discharge allowance 721 Pa'])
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
                    def search(value):
                        evaluate(f"""(() => {{
                          const box = document.querySelector('#search-input');
                          box.value = {json.dumps(value)};
                          box.dispatchEvent(new Event('input'));
                        }})()""")
                    command('Page.navigate', url=origin + '/folders/')
                    visible("!!document.querySelector('.native-folder')")
                    click('add-folder-btn')
                    visible("document.querySelector('#folder-dialog').open")
                    evaluate("document.querySelector('#folder-path').value = " + json.dumps(str(root)))
                    evaluate("document.querySelector('#folder-form').requestSubmit()")
                    visible("document.querySelector('#table-body')?.textContent.includes('Проверка давления')")
                    assert evaluate("!document.querySelector('#source-folder, #source-index, #lab-mode, #refine-search')")
                    search('давление')
                    visible("document.querySelector('#lab-results h2')?.textContent === 'давление-проект.txt'")
                    assert evaluate("document.querySelector('#lab-results a[href*=document]').search.includes('fixture-doc')")
                    visible("document.querySelector('#table-body mark')?.textContent.toLowerCase().includes('давлен')")
                    evaluate("""(() => {
                      const fetchOriginal = window.fetch;
                      window.fetch = async (path, options) => {
                        if (path === '/api/light/frontend') return Response.json({indexed_attachments: true});
                        if (path === '/api/light/library') {
                          const library = await (await fetchOriginal(path, options)).json();
                          for (const dataset of library.datasets) dataset.chunk_count = 1;
                          return Response.json(library);
                        }
                        if (path === '/api/rag/sources/call' && JSON.parse(options.body).args.view === 'passages') {
                          const source = {doc_id: 'fixture-doc', doc_name: 'давление-проект.txt',
                            dataset_id: """ + json.dumps(dataset) + """};
                          return Response.json({result: {passages: [{text: 'Сохранённый фрагмент о давлении.', source}]}});
                        }
                        return fetchOriginal(path, options);
                      };
                    })()""")
                    search('давление')
                    visible("document.querySelector('#lab-results blockquote')?.textContent.includes('Сохранённый фрагмент')")
                    assert evaluate("document.querySelectorAll('#lab-results article').length === 1")
                    capture('indexed-search.png')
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
                    command('Page.navigate', url=origin + '/qdrant-visualizer/search.html?q=%D0%B4%D0%B0%D0%B2%D0%BB%D0%B5%D0%BD%D0%B8%D0%B5&dataset=' + dataset)
                    visible("location.pathname === '/folders/' && document.querySelector('#lab-results article') !== null")
                    assert evaluate("document.querySelector('#indexed-results-title').textContent === 'В наборе «Fixture»'")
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
                    evaluate("window.dispatchEvent(new KeyboardEvent('keydown', {key:'Escape'}))")
                    search('давление')
                    visible("!document.querySelector('#indexed-results').hidden")
                    assert evaluate("document.documentElement.scrollWidth <= innerWidth")
                    if args.pdfium:
                        command('Emulation.clearDeviceMetricsOverride')
                        request = Request(origin + '/folders/api/switch-root',
                            data=json.dumps({'path':str(pdf_root)}).encode(),
                            headers={'Content-Type':'application/json'})
                        with urlopen(request) as response:
                            assert response.status == 202
                        command('Page.navigate', url=origin + '/folders/')
                        visible("document.querySelector('#table-body')?.textContent.includes('000247.pdf')")
                        evaluate("""(() => {
                          let box = document.querySelector('#search-input');
                          box.value = 'Discharge allowance 721';
                          box.dispatchEvent(new Event('input'));
                        })()""")
                        visible("document.querySelector('#table-body mark')?.textContent.includes('Discharge')")
                        evaluate("document.querySelector('#table-body tr[data-id]').click()")
                        visible("document.querySelector('#insp-name')?.textContent === '000247.pdf'")
                        evaluate("document.querySelector('#insp-ask-input').value='Discharge allowance 721'")
                        click('insp-ask-submit')
                        visible("!!document.querySelector('#insp-ask-result .ask-citations a')")
                        link = evaluate("document.querySelector('#insp-ask-result .ask-citations a').href")
                        assert link.endswith(f'?sha256={hashlib.sha256(pdf.read_bytes()).hexdigest()}#page=2')
                        with urlopen(link) as response:
                            assert response.headers.get_content_type() == 'application/pdf'
                            assert response.read() == pdf.read_bytes()
                        capture('folder-pdf-citation.png')
                        evaluate("document.querySelector('#insp-ask-result .ask-citations a').id='fixture-pdf-citation'")
                        click('fixture-pdf-citation')
                        wait_for(lambda: any(target['url'] == link
                            for target in command('Target.getTargets')['targetInfos']))
                    command('Emulation.clearDeviceMetricsOverride')
                    request = Request(origin + '/folders/api/switch-root',
                        data=json.dumps({'path':str(zip_root)}).encode(),
                        headers={'Content-Type':'application/json'})
                    with urlopen(request) as response:
                        assert response.status == 202
                    command('Page.navigate', url=origin + '/folders/')
                    visible("document.querySelector('#table-body')?.textContent.includes('000247.zip')")
                    evaluate("""(() => {
                      const fetchOriginal = window.fetch;
                      window.automaticRefinement = [];
                      window.fetch = async (...args) => {
                        const response = await fetchOriginal(...args);
                        if (String(args[0]).startsWith('api/search/semantic?')) {
                          window.automaticRefinement.push(response.status);
                        }
                        return response;
                      };
                    })()""")
                    search('паспорт напряжение проверка')
                    visible("document.querySelector('#table-body')?.textContent.includes('000249.txt')")
                    visible("window.automaticRefinement.includes(422)")
                    visible("document.querySelector('#table-body')?.textContent.includes('000249.txt')")
                    search('Duct reinforcement allowance 718')
                    visible("document.querySelector('#table-body mark')?.textContent.includes('Duct')")
                    evaluate("document.querySelector('#table-body tr[data-id]').click()")
                    visible("document.querySelector('#insp-name')?.textContent === '000247.zip'")
                    evaluate("document.querySelector('#insp-ask-input').value='Duct reinforcement allowance 718'")
                    click('insp-ask-submit')
                    visible("document.querySelector('#insp-ask-result .ask-citations a')?.textContent.includes('folder/member-0003.txt')")
                    link = evaluate("document.querySelector('#insp-ask-result .ask-citations a').href")
                    assert link.endswith(f'?sha256={hashlib.sha256(zip_file.read_bytes()).hexdigest()}&member=0')
                    downloads = base / 'downloads'
                    downloads.mkdir()
                    command('Browser.setDownloadBehavior', behavior='allow', downloadPath=str(downloads))
                    evaluate("document.querySelector('#insp-ask-result .ask-citations a').id='fixture-zip-member'")
                    click('fixture-zip-member')
                    wait_for(lambda: (downloads / 'member-0003.txt').is_file())
                    assert (downloads / 'member-0003.txt').read_bytes() == attached
                    evaluate("""(() => {
                      const box = document.querySelector('#search-input');
                      box.value = 'МТ-719';
                      box.dispatchEvent(new Event('input'));
                    })()""")
                    visible("document.querySelector('#table-body')?.textContent.includes('000248.epub')")
                    evaluate("document.querySelector('#table-body tr[data-id]').click()")
                    visible("document.querySelector('#insp-name')?.textContent === '000248.epub'")
                    evaluate("document.querySelector('#insp-ask-input').value='МТ-719'")
                    click('insp-ask-submit')
                    visible("document.querySelector('#insp-ask-result .ask-citations a')?.textContent.includes('Проверка реле')")
                    visible("document.querySelector('#insp-ask-result .ask-citations small')?.textContent === 'a.xhtml'")
                    link = evaluate("document.querySelector('#insp-ask-result .ask-citations a').href")
                    assert link.endswith(f'?sha256={hashlib.sha256(epub.read_bytes()).hexdigest()}&attachment=true')
                    evaluate("document.querySelector('#insp-ask-result .ask-citations a').id='fixture-epub'")
                    click('fixture-epub')
                    wait_for(lambda: (downloads / '000248.epub').is_file())
                    assert (downloads / '000248.epub').read_bytes() == epub.read_bytes()
                    assert evaluate("window.automaticRefinement.length === 1")
                with_browser(args.chrome, base, journey)
                print('Unified folder and library search, automatic refinement fallback, PDF citations when enabled, ZIP and EPUB downloads, chat attachment, reindex and mobile navigation passed.')
            finally:
                process.terminate()


if __name__ == '__main__':
    main()
