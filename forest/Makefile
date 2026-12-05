export CARGO_INCREMENTAL := 0

.PHONY: verify test pre-push

verify:
	cargo check --release --locked --offline
	node --input-type=module --check < web/app.js
	python3 -c 'import json; v=json.load(open("config/version.json"))["version"]; assert ("version = " + json.dumps(v)) in open("Cargo.toml").read().split("[dependencies]")[0].splitlines()'

test:
	cargo build --release --locked --offline
	LES_LLM_DISABLE=1 LES_SEMANTIC_AUTO=1 python3 -m unittest discover -s tests -p 'test_*.py' -v

pre-push: verify test
