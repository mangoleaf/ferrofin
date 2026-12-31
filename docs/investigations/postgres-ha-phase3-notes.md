# PostgreSQL HA phase 3: SyncPlay and Quick Connect notes

Recorded deviations from the design draft in
`design/ha-state-in-db:docs/investigations/postgres-ha-state-design.md`
(phase 3 at migration 0058 there; this branch is at 0069 after phases 1 and 2).

- **Migration 0069** adds `FerrofinSyncPlayGroups`, `FerrofinSyncPlayMembers`
  and `FerrofinQuickConnectRequests` in both the SQLite and PostgreSQL chains.
- **No stored authentication result.** The request table has no `Result`
  column and never stores an access token. Authorization is one guarded
  `UPDATE` that records the user and moves the expiry to one minute; the secret
  exchange claims the row once and only then mints the session and token through
  `SessionManager::authenticate_direct`. A failed mint releases the claim; a
  crash after the claim consumes the request rather than leaving a partial
  result.
- **Sweep guard.** Until phase 4 introduces `FerrofinLeases`, the SyncPlay
  sweep uses the transaction-scoped PostgreSQL advisory lock
  `sweep:syncplay` followed by the `syncplay` write lock. Phase 4 replaces it
  with the fenced lease table and removes the second lock ordering.
- **Database clock.** SyncPlay wait deadlines and persisted group/member
  timestamps use `cluster_sessions::database_now_ms()` inside the operation's
  transaction; Quick Connect expiry and authorization/claim timestamps are
  database-clock SQL expressions.
- **Bus delivery.** Each PostgreSQL-backed SyncPlay manager starts a
  manager-lifetime consumer in `with_cluster` that polls the `syncplay` topic
  with a per-process cursor anchored before membership can begin and serialises
  cursor read/delivery/advance. The poll interval is a latency fallback; phase 4
  moves this consumer onto the shared `LISTEN`/`NOTIFY` watcher.
