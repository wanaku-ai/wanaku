---
title: Import JSON files into redb
description: Import Wanaku registry data, audit events, revision history, and plugin settings into a local redb database without changing the source JSON files.
---

# Import JSON files into redb

The importer reads the existing persistence directory. It creates `wanaku.redb` in that directory.
The importer does not change the source files. It does not merge records into an existing database.

1. Stop all Wanaku processes that use the directory.
2. Back up the directory.
3. Set `WANAKU_PERSIST_PATH` to its absolute path.
4. Run the importer with the server account. The importer is part of the server binary.

   ```bash
   wanaku-server import "$WANAKU_PERSIST_PATH"
   ```

5. After a successful import, set `WANAKU_PERSIST_BACKEND=redb` for the server.
6. Start Wanaku with the same startup configuration and persistence directory.

## Import in a container

The container image contains the importer. Use the image version that you plan to run. Mount the same volume as the server:

```bash
podman stop wanaku
podman run --rm -v wanaku-data:/data/registry \
  quay.io/wanaku/wanaku-server:<version> import /data/registry
```

On Kubernetes, scale the deployment to zero replicas. Then run a pod with the same image, volume, and security context, and with the arguments `import /data/registry`.

## Input and validation

The importer accepts the following files. Missing files supply empty collections.
The directory must contain at least one record.

| File | Data |
| --- | --- |
| `registry.json` | Runtime registry entries and credential binding references |
| `audit-events.json` | Retained audit events in increasing sequence order |
| `action-policy-revisions.json` | Action policy history and revision counters |
| `evaluator-revisions.json` | Evaluator history and revision counters |
| `plugins-config.json` | Plugin service targets |

Use only trusted files from Wanaku. Audit records retain the redaction applied at capture.
The importer checks the record formats, namespace graph, registry keys, binding definitions, revision order, active revision IDs, audit schema, and event identities.
The importer skips enabled entries from forward discovery. It keeps disabled overrides.
Startup applies the [normal precedence rules](persistence.md) and discovers inventory again.
The importer does not resolve secrets or contact upstream services.
WASM tool handler files and components stay in place.

## Recovery and retries

The importer uses the database schema of the current binary. It writes a temporary database in the same directory.
It closes and syncs the database before it publishes the file under the final name.
If validation or a write fails before publication, correct the source in a backup copy and repeat the procedure.
A process interruption can leave an unused temporary file.

If `wanaku.redb` exists, the command reports that it already exists and exits with an error.
This includes a repeat run after a successful import. No records are appended or replaced.
If a failure occurs after publication, keep the database and check it before startup.
To repeat an import from the beginning, use a fresh copy of the JSON backup in a separate directory.
An unsupported database schema requires a compatible binary or an explicit migration.
To return to the old JSON state, use the backup with the file backend. JSON files do not contain changes made after the switch to redb.

## Upgrade a database that uses JSON feature files

Use this procedure if your previous redb installation kept revision history and plugin overrides in JSON.

1. Stop Wanaku.
2. Back up the complete persistence directory.
3. Create a separate empty directory for the new installation.
4. Copy the revision files and `plugins-config.json` from the backup to the new directory.
5. Copy the WASM tool handler files and components if you use them.
6. Set `WANAKU_PERSIST_PATH` to the new directory.
7. Supply the path to the offline database in the backup.

   ```bash
   wanaku-server import \
     "$WANAKU_PERSIST_PATH" --base-database /path/to/backup/wanaku.redb
   ```

8. After a successful import, start Wanaku with the redb backend and the new directory.

The importer opens only a temporary copy of the base database.
It refuses a base database that already contains revisions, revision counters, or plugin overrides.
It also refuses `registry.json` or `audit-events.json` in the new directory.
