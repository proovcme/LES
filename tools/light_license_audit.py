"""Collect actual bundled Python notices and reject retired incompatible readers."""
from __future__ import annotations
import argparse
import importlib.metadata as metadata
import json
from pathlib import Path
import re
import shutil
import subprocess

BLOCKED = {'pymupdf', 'pymupdf4llm', 'pymupdf-layout', 'extract-msg', 'pcodedmp', 'oletools'}


def collect(site: Path, output: Path, *, only: str | None = None):
    distributions = sorted(metadata.distributions(path=[str(site)]), key=lambda d: d.metadata['Name'].lower())
    inventory = []
    for distribution in distributions:
        name, version = distribution.metadata['Name'], distribution.version
        if only is not None and name.lower() != only:
            continue
        if name.lower() in BLOCKED:
            raise ValueError(f'Retired dependency in release: {name}')
        destination = output / re.sub(r'[^a-zA-Z0-9_.-]', '_', name)
        destination.mkdir(parents=True, exist_ok=True)
        meta = distribution.metadata
        copied = []
        for file in distribution.files or []:
            parts = Path(str(file)).parts
            if not any(re.search(r'(?i)(licen[sc]es?|copying|notice|copyright|authors)([._-]|$)', part) for part in parts):
                continue
            source = Path(distribution.locate_file(file)).resolve()
            if not source.is_relative_to(site.resolve()) or not source.is_file():
                continue
            relative = Path(*[part for part in parts if part not in ('.', '..')])
            target = destination / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target)
            copied.append(target.relative_to(output).as_posix())
        classifiers = [v for v in meta.get_all('Classifier') or [] if v.startswith('License ::')]
        (destination / 'METADATA.txt').write_text(distribution.read_text('METADATA') or '', encoding='utf-8')
        inventory.append({'name': name, 'version': version,
                          'license': str(meta.get('License-Expression') or meta.get('License') or ''),
                          'license_classifiers': classifiers, 'notices': copied,
                          'source': f'https://pypi.org/project/{name}/{version}/#files'})
    if only is not None:
        if not inventory or not inventory[0]['notices']:
            raise ValueError(f'Missing third-party notices for {only}')
        return inventory
    (output / 'python-packages.json').write_text(json.dumps(inventory, ensure_ascii=False, indent=2), encoding='utf-8')
    (output / 'README.txt').write_text(
        'Third-party components retain their original licenses; the LES license does not replace them.\n'
        'Python source distributions: exact version links in python-packages.json.\n'
        'Pure-Python MPL components are supplied in source form in Lib/site-packages of the optional Python component.\n'
        'Native component sources, including orjson, are available through those versioned source links.\n', encoding='utf-8')
    return inventory


def stage_skill_notices(skill: Path):
    output = skill / 'THIRD_PARTY_NOTICES'
    output.mkdir()
    collect(skill / 'Lib/site-packages', output / 'python')
    shutil.copy2(skill / 'LICENSE.txt', output / 'Python-LICENSE.txt')


def stage_notices(root: Path, payload: Path, *, platform="x86_64-pc-windows-msvc"):
    output = payload / 'THIRD_PARTY_NOTICES'
    shutil.copytree(root / 'licenses', output / 'native', dirs_exist_ok=True)
    packages, seen = [], set()
    manifests = ['desktop/light/src-tauri/Cargo.toml', 'core/Cargo.toml']
    if (payload / 'native/runtime/runtime-receipt.json').is_file():
        manifests.append('runtime/Cargo.toml')
    api_receipt = payload / 'native/api/api-receipt.json'
    api_features = []
    if api_receipt.is_file():
        manifests.append('api/Cargo.toml')
        api_features = json.loads(api_receipt.read_text(encoding='utf-8')).get('features', [])
    if (payload / 'native/parsers/parser-receipt.json').is_file():
        manifests.append('parsers/Cargo.toml')
    for manifest in manifests:
        command = ['cargo', 'metadata', '--locked', '--offline', '--format-version', '1',
                   '--filter-platform', platform, '--manifest-path', str(root / manifest)]
        if manifest == 'api/Cargo.toml' and api_features:
            command.extend(['--features', ','.join(api_features)])
        result = subprocess.run(command, stdout=subprocess.PIPE, check=True, encoding='utf-8')
        cargo = json.loads(result.stdout)
        resolved = {node['id'] for node in cargo['resolve']['nodes']}
        for package in cargo['packages']:
            identity = (package['name'], package['version'])
            if package['id'] not in resolved or package['name'] in {'les-light','les-core','les-runtime','les-api','les-vector','les-document-parsers'} or identity in seen:
                continue
            seen.add(identity)
            source = Path(package['manifest_path']).parent
            directory = output / 'rust' / f"{package['name']}-{package['version']}"
            directory.mkdir(parents=True, exist_ok=True)
            for path in source.rglob('*'):
                if path.is_file() and re.search(r'(?i)(licen[sc]e|copying|notice|copyright)', path.name):
                    target = directory / path.relative_to(source)
                    target.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(path, target)
            packages.append({'name':package['name'], 'version':package['version'], 'license':package['license'],
                             'source':f"https://crates.io/crates/{package['name']}/{package['version']}"})
    (output / 'rust-packages.json').write_text(json.dumps(packages,indent=2),encoding='utf-8')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    print(f'Collected notices for {len(collect(args.site, args.output))} Python packages')
