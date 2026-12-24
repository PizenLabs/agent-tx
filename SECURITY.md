# Security Policy

## Supported versions

The latest released version receives security fixes.

## Reporting a vulnerability

Please **do not** open a public issue for security problems.

Report privately through GitHub's [private vulnerability reporting](https://github.com/PizenLabs/agent-tx/security/advisories/new).
Include:

- a description of the issue and its impact,
- steps to reproduce (or a proof of concept),
- affected version and platform.

We will acknowledge the report and coordinate a fix and disclosure timeline
with you.

## Scope notes

`agent-tx` runs untrusted commands inside a shadow workspace and scrubs
environment variables before execution, but it is **not** a security sandbox:
processes share the host kernel and user privileges. Policy tiers and the
approval token are guardrails against accidental/destructive actions, not a
defense against a malicious local attacker.
