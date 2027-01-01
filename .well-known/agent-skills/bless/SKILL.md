---
name: bless
description: A commandline helper to bless development runs.
---

# bless Documentation

A commandline helper to bless development runs.

## Canonical Endpoints

- Home: `https://bless.rgoswami.me/`
- Concise summary: `https://bless.rgoswami.me/llms.txt`
- Full reference: `https://bless.rgoswami.me/llms-full.txt`
- Sitemap: `https://bless.rgoswami.me/sitemap.xml`
- Source repository: `https://github.com/HaoZeke/bless`

## Key Pages

- [bless](https://bless.rgoswami.me/): CLI logging helper for repeated runs with metadata tracking.
- [Changelog](https://bless.rgoswami.me/changelog.html): All notable changes to this project will be documented in this file. See conventional commits for commit guidelines.
- [Contributing](https://bless.rgoswami.me/contributing/index.html): For MongoDB persist development:
- [Store logs in MongoDB](https://bless.rgoswami.me/howto/mongodb-setup.html): bless can store compressed log blobs in MongoDB alongside metadata (command, duration, timestamps, label, run_uuid).
- [Stream logs to a central server](https://bless.rgoswami.me/howto/serve-mode.html): Serve mode lets multiple bless clients stream logs to a central server via Cap’n Proto RPC.
- [Check a run after moving its logs](https://bless.rgoswami.me/howto/verify-a-run.html): A log can move to another machine after a job exits.
- [Cap’n Proto Schema](https://bless.rgoswami.me/reference/capnp-schema.html): bless owns two Cap’n Proto schemas:
- [CLI Reference](https://bless.rgoswami.me/reference/cli.html): Read a single UTF-8 JSON object from the named regular file, up to 64 KiB. The command reads no configuration file by default.
- [Log Format](https://bless.rgoswami.me/reference/log-format.html): Each line follows the pattern:
- [Quickstart](https://bless.rgoswami.me/tutorials/quickstart.html): By the end of this tutorial you will have:
