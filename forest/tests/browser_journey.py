"""Optional installed-layout smoke test. Requires Chrome and Python websockets.sync."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
from urllib.request import urlopen

from websockets.sync.client import connect

if __package__:
    from .test_forest import BINARY, Server
else:
    from test_forest import BINARY, Server


def wait_for(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(.075)
    raise TimeoutError("Timed out waiting for browser state")


def with_browser(chrome, base, journey):
    profile = base / "chrome-profile"
    with subprocess.Popen([chrome, "--headless", "--window-size=1440,1000", "--no-first-run", "--disable-background-networking",
                           "--remote-debugging-port=0", f"--user-data-dir={profile}", "about:blank"],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as browser:
        try:
            port_file = profile / "DevToolsActivePort"
            port = wait_for(lambda: port_file.read_text().splitlines()[0] if port_file.exists() else None)
            with urlopen(f"http://127.0.0.1:{port}/json/list", timeout=5) as pages:
                target = next(page for page in json.load(pages) if page["type"] == "page")
            with connect(target["webSocketDebuggerUrl"]) as ws:
                sequence = 0

                def command(method, **params):
                    nonlocal sequence
                    sequence += 1
                    ws.send(json.dumps(dict(id=sequence, method=method, params=params)))
                    while True:
                        message = json.loads(ws.recv(timeout=8))
                        if message.get("id") == sequence:
                            if "error" in message: raise RuntimeError(message["error"])
                            return message.get("result")

                def evaluate(expression):
                    result = command("Runtime.evaluate", expression=expression, returnByValue=True)
                    if "exceptionDetails" in result: raise RuntimeError(result["exceptionDetails"])
                    return result["result"].get("value")

                def click(button):
                    point = evaluate(f"""(() => {{
                      const b = document.getElementById('{button}');
                      b.scrollIntoView({{block:'center', inline:'center'}});
                      const r = b.getBoundingClientRect();
                      const under = document.elementFromPoint(r.x+r.width/2,r.y+r.height/2);
                      if (!b.contains(under)) throw Error('Obscured: {button} by ' + under?.outerHTML.slice(0,200));
                      if (b.disabled || !r.width || !r.height) throw Error('Unavailable: {button}');
                      return [r.x + r.width / 2, r.y + r.height / 2];
                    }})()""")
                    for action in ["mousePressed","mouseReleased"]:
                        command("Input.dispatchMouseEvent", type=action, x=point[0], y=point[1],
                                button="left",clickCount=1)

                journey(command, evaluate, click)
        finally:
            browser.terminate()


def exercise_browser(chrome, server, base):
    def journey(command, evaluate, click):
        command("Page.navigate", url=f"http://127.0.0.1:{server.port}")
        wait_for(lambda: evaluate("document.querySelector('#status-text')?.textContent.includes('0 из 1')"))
        click("organize-open")
        wait_for(lambda: evaluate("!!document.querySelector('.org-check')"))
        click("org-apply")
        wait_for(lambda: evaluate("document.querySelector('#org-feedback').textContent.includes('Скопировано файлов: 1') && !document.querySelector('#org-undo').classList.contains('hidden')"))
        dst, = (server.root / "_ЛЕС_Раскладка").rglob("example.txt")
        dst.write_text("Edited copy")
        click("org-undo")
        wait_for(lambda: evaluate("document.querySelector('#org-feedback').textContent.includes('Требуют проверки: 1') && !document.querySelector('#org-undo').disabled"))
        assert dst.read_text() == "Edited copy"
        dst.write_text("Before")
        click("org-undo")
        wait_for(lambda: evaluate("document.querySelector('#org-feedback').textContent.includes('Отменено: 1')"))
        assert not dst.exists() and (server.root / "example.txt").read_text() == "Before"
    with_browser(chrome, base, journey)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--chrome", required=True, type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="les-forest-browser-") as scratch:
        base = Path(scratch).resolve()
        root = base / "corpus"
        root.mkdir()
        (root / "example.txt").write_text("Before")
        installed = base / "app" / "les-forest"
        installed.parent.mkdir()
        server = Server(base, root, binary=installed)
        try:
            if args.baseline:
                shutil.copy2(args.baseline, installed)
                status = server.start()
                assert status["total_files"] == 1
                server.stop()
            shutil.copy2(BINARY, installed)
            assert digest(installed) == digest(BINARY)
            server.start()
            exercise_browser(args.chrome, server, base)
            print("Chrome copy, conflict, retry and neural status passed; candidate SHA-256", digest(installed))
            server.stop()
            if args.baseline:
                shutil.copy2(args.baseline, installed)
                assert server.start()["total_files"] == 1
                assert (root / "example.txt").read_text() == "Before"
                print("Rollback passed; baseline SHA-256", digest(installed))
        finally:
            server.stop()


if __name__ == "__main__":
    main()
