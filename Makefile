# agent-tx — common developer tasks.
#
# Override variables on the command line, e.g.:
#   make install PREFIX=/usr/local
# The default prefix is user-writable; use `sudo make install PREFIX=/usr/local`
# for a system-wide install.

CARGO   ?= cargo
PREFIX  ?= $(HOME)/.local
DESTDIR ?=
BIN     := tx
ALIAS   := agent-tx

.DEFAULT_GOAL := help

.PHONY: help build release test check lint fmt fmt-check clippy install uninstall clean

## help: Show this help
help:
	@awk 'BEGIN {FS = ": "} /^## / {printf "  \033[36m%-10s\033[0m %s\n", substr($$1, 4), $$2}' $(MAKEFILE_LIST)

## build: Compile debug binaries
build:
	$(CARGO) build --locked

## release: Compile optimized release binaries
release:
	$(CARGO) build --locked --release

## test: Run the test suite
test:
	$(CARGO) test --locked --all

## fmt: Format the workspace
fmt:
	$(CARGO) fmt --all

## fmt-check: Verify formatting without modifying files
fmt-check:
	$(CARGO) fmt --all -- --check

## clippy: Lint all targets, denying warnings
clippy:
	$(CARGO) clippy --all-targets --locked -- -D warnings

## lint: Run formatting check and clippy
lint: fmt-check clippy

## check: Run everything CI runs (lint + tests)
check: lint test

## install: Install tx (and the agent-tx alias) into $(DESTDIR)$(PREFIX)/bin
install: release
	install -d "$(DESTDIR)$(PREFIX)/bin"
	install -m 0755 "target/release/$(BIN)" "$(DESTDIR)$(PREFIX)/bin/$(BIN)"
	ln -sf "$(BIN)" "$(DESTDIR)$(PREFIX)/bin/$(ALIAS)"

## uninstall: Remove the installed tx binary and agent-tx alias
uninstall:
	rm -f "$(DESTDIR)$(PREFIX)/bin/$(BIN)" "$(DESTDIR)$(PREFIX)/bin/$(ALIAS)"

## clean: Remove build artifacts
clean:
	$(CARGO) clean
