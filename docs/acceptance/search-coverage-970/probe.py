"""Offline function-level replay for the build 970 search review."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[3]
RETRIEVAL = ROOT / "api/src/chat/tools/sources/retrieval.rs"
MODULES = RETRIEVAL.with_suffix("")


def function(path, name):
    """Use the production body, with its nested blocks and original imports at the caller."""
    source = path.read_text()
    start = source.index("fn " + name + "(")
    end = source.index("\n}", start) + 2
    return source[start:end]


def program():
    code = ['use serde_json::{json, Value};', 'use std::collections::{BTreeSet, HashSet};']
    for module in ("bm25", "retrieval_fusion", "lexical", "unicode"):
        code.append(f'#[path=r#"{ROOT}/core/src/{module}.rs"#] mod {module};')
    for name in ("reading_units", "indexed_neighbors", "original_reader"):
        code.append(function(RETRIEVAL, name))
    for name in ("key", "chars", "prefix"):
        code.append(function(MODULES / "packing.rs", name))
    code.append("mod books { use super::*;")
    for name in ("names", "remove_unrequested_books", "update_count"):
        code.append("pub " + function(MODULES / "indexed_workbooks.rs", name))
    code.append("}")
    code.append(Path(__file__).with_name("cases.rs").read_text())
    return "\n".join(code)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="les-search-coverage-") as directory:
        work = Path(directory)
        (work / "src").mkdir()
        (work / "src/main.rs").write_text(program())
        shutil.copyfile(ROOT / "core/Cargo.lock", work / "Cargo.lock")
        manifest = (ROOT / "core/Cargo.toml").read_text().splitlines()
        deps = ("serde_json =", "regex =", "qdrant-rust-stemmers =", "rusqlite =")
        (work / "Cargo.toml").write_text(
            '[package]\nname="les-search-review"\nversion="0.0.0"\nedition="2021"\n[dependencies]\n'
            + "\n".join(line for line in manifest if line.startswith(deps)) + "\n"
        )
        subprocess.run(["cargo", "run", "--quiet", "--offline"], cwd=work, check=True,
                       env={**os.environ, "CARGO_TARGET_DIR": str(work / "target"),
                            "CARGO_INCREMENTAL": "0", "RUSTFLAGS": "-Awarnings",
                            "CARGO_PROFILE_DEV_DEBUG": "0"})
