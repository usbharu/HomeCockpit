SHELL := /bin/bash
.DEFAULT_GOAL := help

CARGO ?= cargo
NODE ?= node
PNPM ?= pnpm
PYTHON ?= python3

.PHONY: help check-all check-rust check-scripts check-manager \
	check-imcp check-dcs-bios check-utils check-firmware-hcp \
	check-firmware-base check-firmware-upper check-manager-backend

help:
	@printf '%s\n' \
		'HomeCockpit local checks' \
		'' \
		'Usage: make <target>' \
		'' \
		'  check-all             Run Rust, CI script, and Manager frontend checks' \
		'  check-rust            Run all Cargo project checks' \
		'  check-scripts         Run .github/scripts unit tests (Python and Node)' \
		'  check-manager         Install, typecheck, test, and build the Manager frontend' \
		'  check-imcp            imcp workspace checks' \
		'  check-dcs-bios        dcs-bios-rs checks' \
		'  check-utils           utils workspace checks' \
		'  check-firmware-hcp    firmware/hcp checks' \
		'  check-firmware-base   firmware/homecockpit_firmware_base checks' \
		'  check-firmware-upper  firmware/upper_panel_ddi host checks' \
		'  check-manager-backend manager/src-tauri checks'

check-all: check-rust check-scripts check-manager

check-rust: check-imcp check-dcs-bios check-utils check-firmware-hcp \
	check-firmware-base check-firmware-upper check-manager-backend

check-imcp:
	cd imcp && $(CARGO) test --locked --workspace
	cd imcp && $(CARGO) fmt --all -- --check
	cd imcp && $(CARGO) clippy --locked --workspace --lib --bins -- -D warnings

check-dcs-bios:
	cd dcs-bios-rs && $(CARGO) test --locked
	cd dcs-bios-rs && $(CARGO) fmt --all -- --check
	cd dcs-bios-rs && $(CARGO) clippy --locked --lib --bins -- -D warnings

check-utils:
	cd utils && $(CARGO) test --locked
	cd utils && $(CARGO) fmt --all -- --check
	cd utils && $(CARGO) clippy --locked --workspace --lib --bins -- -D warnings

check-firmware-hcp:
	cd firmware/hcp && $(CARGO) test --locked
	cd firmware/hcp && $(CARGO) fmt --all -- --check
	cd firmware/hcp && $(CARGO) clippy --locked --lib --bins -- -D warnings

check-firmware-base:
	cd firmware/homecockpit_firmware_base && $(CARGO) test --locked
	cd firmware/homecockpit_firmware_base && $(CARGO) fmt --all -- --check
	cd firmware/homecockpit_firmware_base && $(CARGO) clippy --locked --lib --bins -- -D warnings

check-firmware-upper:
	cd firmware/upper_panel_ddi && host="$$(rustc -vV | awk '/^host:/ { print $$2 }')" && CARGO_BUILD_TARGET="$$host" $(CARGO) test --locked --lib --no-default-features
	cd firmware/upper_panel_ddi && $(CARGO) fmt --package upper_panel_ddi -- --check

check-manager-backend:
	cd manager/src-tauri && $(CARGO) test --locked
	cd manager/src-tauri && $(CARGO) fmt --all -- --check
	cd manager/src-tauri && $(CARGO) clippy --locked --lib --bins -- -D warnings

check-scripts:
	PYTHONDONTWRITEBYTECODE=1 $(PYTHON) -m unittest discover -s .github/scripts/tests -p 'test_*.py' -v
	$(NODE) --test .github/scripts/tests/*.test.cjs

check-manager:
	cd manager && $(PNPM) install --frozen-lockfile
	cd manager && $(PNPM) run typecheck
	cd manager && $(PNPM) run test
	cd manager && $(PNPM) run build
