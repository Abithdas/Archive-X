# SQLite (WAL) lock contention in a Python/FastAPI desktop app

Research note, 2026-11-29. Scope: why Archive X can freeze when threads contend for the database, and what the primary sources say to do about it.
Sources were fetched on the date above. Quotes are verbatim and short; everything else is paraphrase.

Source access: sqlite.org, docs.python.org, fastapi.tiangolo.com, starlette.dev, the CPython repo on GitHub and arpitbhayani.me were read directly.
**The Medium article (medium.com/skillstuff/7-database-locking-problems-...) returned HTTP 403 to a script. It was not read and nothing here relies on it. No mirror was used.**
The Arpit Bhayani article is a third-party blog (secondary), so it is used only for general deadlock vocabulary.

## 1. SQLite fundamentals

### 1.1 Single-writer model
- In WAL mode, "readers do not block writers and a writer does not block readers", and "since there is only one WAL file, there can only be one writer at a time". https://www.sqlite.org/wal.html
- In rollback-journal locking, "Only a single RESERVED lock may be active at one time, though multiple SHARED locks can coexist with a single RESERVED lock". https://www.sqlite.org/lockingv3.html
- Two connections in one process are separate writers as far as SQLite is concerned. A second write transaction on another connection gets SQLITE_BUSY. "The BEGIN IMMEDIATE might fail with SQLITE_BUSY if another write transaction is already active on another database connection." https://www.sqlite.org/lang_transaction.html

### 1.2 Why readers do not block in WAL
- Writers only append to the WAL, so "writers do nothing that would interfere with the actions of readers". Each read transaction sees a consistent snapshot (an "end mark" in the WAL). https://www.sqlite.org/wal.html
- Caveat: "This is mostly true." Some obscure cases still return SQLITE_BUSY to a reader, for example another connection holding the database in exclusive locking mode, so applications should be prepared for that. https://www.sqlite.org/wal.html (section 9, "Sometimes Queries Return SQLITE_BUSY In WAL Mode")

### 1.3 Checkpoints and starvation by long readers
- A checkpoint "must stop when it reaches a page in the WAL that is past the end mark of any current reader", so "a long-running read transaction can prevent a checkpointer from making progress". https://www.sqlite.org/wal.html
- The WAL is only rewound to the start when no reader is still using it. Otherwise it keeps growing. https://www.sqlite.org/wal.html
- A large WAL slows reads: "read performance deteriorates as the WAL file grows in size". https://www.sqlite.org/wal.html
- Automatic checkpoints run when the WAL reaches 1000 pages (default). "All automatic checkpoints are PASSIVE." https://www.sqlite.org/pragma.html#pragma_wal_autocheckpoint and https://www.sqlite.org/wal.html
- `wal_checkpoint` modes (https://www.sqlite.org/pragma.html#pragma_wal_checkpoint):
  - PASSIVE does as much as it can "without waiting for any database readers or writers" and the busy handler is never invoked.
  - FULL waits (invokes the busy handler) for writers and readers to reach the latest snapshot. "FULL blocks concurrent writers while it is running, but readers can proceed."
  - RESTART additionally waits for readers to finish with the log.
  - TRUNCATE is RESTART plus truncating the WAL file to zero bytes.
  - The returned first column is 1 if a FULL, RESTART or TRUNCATE checkpoint was blocked from completing.
- Consequence: a held cursor or an open read transaction on a read-only connection pins a snapshot. It can stop the WAL from resetting, however often PASSIVE checkpoints run.

### 1.4 busy_timeout and what it cannot fix
- `PRAGMA busy_timeout` is an alternative to `sqlite3_busy_timeout()`. Each connection has only one busy handler, and setting a timeout replaces any previous handler. https://www.sqlite.org/pragma.html#pragma_busy_timeout
- The handler is called "whenever an attempt is made to access a database table ... when another thread or process has the table locked". https://www.sqlite.org/c3ref/busy_handler.html
- It is not a guarantee: "The presence of a busy handler does not guarantee that it will be invoked when there is lock contention. If SQLite determines that invoking the busy handler could result in a deadlock, it will go ahead and return SQLITE_BUSY." https://www.sqlite.org/c3ref/busy_handler.html
- Python's `sqlite3.connect(timeout=5.0)` is the same mechanism: how long to wait "before raising an OperationalError when a table is locked". https://docs.python.org/3/library/sqlite3.html#sqlite3.connect

### 1.5 BEGIN DEFERRED upgrade failure vs BEGIN IMMEDIATE
- The default is DEFERRED: no lock is taken until first access. If the first statement is a SELECT, a read transaction starts, and "Subsequent write statements will upgrade the transaction to a write transaction if possible, or return SQLITE_BUSY". https://www.sqlite.org/lang_transaction.html
- Upgrade fails if another connection "has already modified the database or is already in the process of modifying the database". https://www.sqlite.org/lang_transaction.html
- SQLite's own example: one connection holds a read lock and tries to promote it to reserved, while another holds reserved and tries to go to exclusive. "SQLite returns SQLITE_BUSY for the first process, hoping that this will induce the first process to release its read lock". It does not wait, so busy_timeout is bypassed. https://www.sqlite.org/c3ref/busy_handler.html
- IMMEDIATE "start[s] a new write immediately", so the wait for the write lock happens up front, where the busy handler can wait, instead of mid-transaction. In WAL mode, EXCLUSIVE and IMMEDIATE are the same. https://www.sqlite.org/lang_transaction.html
- Python detail: with the default legacy transaction control, `execute()` opens a transaction implicitly (a plain BEGIN, so DEFERRED) before INSERT/UPDATE/DELETE/REPLACE if none is open. `isolation_level` can be changed to "IMMEDIATE", and the docs recommend the `autocommit` attribute over `isolation_level`. https://docs.python.org/3/library/sqlite3.html#transaction-control

### 1.6 Short transactions and batching
- WAL is built for "very fast" short write transactions, and one writer at a time means time inside a write transaction is time every other writer waits. https://www.sqlite.org/wal.html
- Long transactions raise deadlock probability in any database ("The longer a transaction runs, the more likely it is to conflict"). That is a general statement from a secondary source, and in SQLite the equivalent is simply a longer exclusive-writer window. https://arpitbhayani.me/blogs/database-deadlocks/
- Generic remedies in that article: consistent lock ordering, short transactions, and no external calls inside a transaction. https://arpitbhayani.me/blogs/database-deadlocks/
- SQLite's docs do not prescribe a batch size. Choosing one and yielding between batches is engineering judgement (see section 4).

### 1.7 Threading
- SQLite modes: single-thread, multi-thread ("safely used by multiple threads provided that no single database connection ... is used in two or more threads at the same time") and serialized ("API calls ... can be made safely from multiple threads"). The default is serialized. https://www.sqlite.org/threadsafe.html
- Serialized mode makes individual calls safe. It does not make a multi-statement transaction atomic across threads, because another thread's statements interleave on the same connection. An application lock around the connection is therefore still needed when several statements form one transaction. This is inferred from the "same as if called in order from a single thread" wording, which applies per call.
- Python `check_same_thread=False` only removes Python's own thread check. See "See threadsafety" under `sqlite3.connect`, and `sqlite3.threadsafety`. https://docs.python.org/3/library/sqlite3.html#sqlite3.threadsafety

## 2. Python lock fairness and timeouts

- Python docs: "When more than one thread is blocked in acquire() waiting for the state to turn to unlocked, only one thread proceeds when a release() call resets the state to unlocked; which one of the waiting threads proceeds is not defined, and may vary across implementations." So Python locks are not documented as FIFO. https://docs.python.org/3/library/threading.html#lock-objects
- A thread that releases and immediately re-acquires can win again, because nothing guarantees the waiters go first. That is the sweep starvation Archive X observed. The docs only say the order is undefined. The re-acquire behaviour is an inference from that, not a quote.
- CPython 3.13 source shows the mechanism and its limit. `PyMutex` waiters that have waited over 1 ms get ownership handed off directly: "If a thread waits on a lock for longer than TIME_TO_BE_FAIR_NS (1 ms), then the unlocking thread directly hands off ownership of the lock. This avoids starvation." https://github.com/python/cpython/blob/3.13/Python/lock.c
  - Before that, the lock is allowed to be barged by whoever gets there first.
  - I did not verify which Python versions' `threading.RLock` use this path, and the repo README names Python 3.12 (README.md line 72). Do not rely on this handoff.
- The CPython source also says outright for its internal read-write lock: "The lock is not fair: if fairness is desired, use an additional PyMutex to serialize writers." https://github.com/python/cpython/blob/3.13/Include/internal/pycore_lock.h
- `Lock.acquire(blocking=True, timeout=-1)`: a positive timeout waits at most that many seconds, returns False if the lock was not acquired, and -1 is an unbounded wait. https://docs.python.org/3/library/threading.html#threading.Lock.acquire
- An RLock must be released by its owner, and `release()` on an unowned lock raises RuntimeError. https://docs.python.org/3/library/threading.html#rlock-objects

## 3. Keeping work off the event loop

- A plain `def` path operation or dependency "is run in an external threadpool that is then awaited, instead of being called directly (as it would block the server)". https://fastapi.tiangolo.com/async/
- An `async def` function that makes a blocking call blocks the event loop. FastAPI's guidance for libraries with no `await` support (it says that is most database libraries) is to use `def`. https://fastapi.tiangolo.com/async/
- Starlette runs sync endpoints through `anyio.to_thread.run_sync`, and "the default thread pool size is only 40 tokens", shared with FastAPI's sync dependencies. https://starlette.dev/threadpool/
  - Implication: 40 threads blocked on one database lock can exhaust the pool, so unrelated sync endpoints queue.
- `asyncio.to_thread(func, ...)` runs a function in a separate thread, propagates the current contextvars, and is "primarily intended to be used for executing IO-bound functions". Directly calling blocking code in a coroutine blocks the loop for its duration. https://docs.python.org/3/library/asyncio-task.html#asyncio.to_thread
- Anything that takes a threading lock inside an `async def` handler, directly, blocks the event loop thread for as long as the lock is contended. That is how a sweep holding the lock froze the loop. This follows from the two points above.

## 4. Patterns (engineering synthesis, anchored to the facts above)

These are not quotes from a source. Each rests on the cited statements.

1. **One writer thread plus a queue.** SQLite allows one writer at a time (section 1.1), so serialising writes through one thread that owns the write connection makes contention explicit and removes the need for a lock around each write call. Callers enqueue a unit of work and wait on a future with a timeout. Python's `queue.Queue` is documented as FIFO, which gives the ordering that a bare lock does not (section 2). Source for FIFO: https://docs.python.org/3/library/queue.html (not fetched in this session, verify before relying on it).
2. **Fair hand-off for a bare lock.** If the global lock stays, fairness has to be added: a ticket or "turnstile" lock in front of it (the CPython comment above recommends an extra mutex to serialise writers), or a mandatory pause or yield after each batch. Archive X's pause between batches is this fix, and it works because the docs give no fairness guarantee.
3. **Short transactions, batch with yields.** Commit per batch. Release the lock, then yield (`time.sleep`, even a small one, or queue the next batch behind waiting callers) so that other waiters can take it.
4. **BEGIN IMMEDIATE for any read-then-write transaction.** Prevents the deferred-upgrade SQLITE_BUSY that bypasses busy_timeout (section 1.5).
5. **Bounded waits.** Acquire the lock with `timeout=`, and turn False into a clear error or a retry, so the event loop never waits indefinitely (section 2).
6. **Keep read cursors short.** Fully consume and close read cursors and end read transactions promptly, so checkpoints can finish (section 1.3).
7. **Event loop never takes the write lock directly.** Use `def` endpoints, or `asyncio.to_thread` / a writer-queue future (section 3).

## What this means for Archive X

Based on reading `telegram_archive/core/db_lock.py`, `Database.__init__`, `_open_steps`, `reading()` and `_begin_immediate_locked` in `telegram_archive/core/database.py`, and `telegram_archive/core/db_maintenance.py`.
Facts from the code: one `sqlite3.connect(..., check_same_thread=False)` write connection guarded by `TrackedRLock` (db_lock.py, a plain `threading.RLock` wrapper); `busy_timeout=5000` on the write connection and `1500` on the read connections; reads use `mode=ro` URI connections with `query_only=ON`; `_begin_immediate_locked` already uses `BEGIN IMMEDIATE`; `wal_autocheckpoint` is not set, so the default 1000 pages applies; `compact()` runs `VACUUM` and `wal_checkpoint(TRUNCATE)` while holding `db.lock`.

Priorities:

1. **Never wait forever on the lock (high, small change).** `TrackedRLock.acquire()` in `db_lock.py` passes `timeout=-1` by default via `__enter__`. Give `__enter__` a finite default (for example 30 s) that raises a clear error and logs `long_holds()`, since `threading.Lock.acquire` supports `timeout` and returns False on expiry (section 2). Keep the existing slow-hold accounting. This turns a silent freeze into a diagnosable error, and it is the cheapest of these changes. Check the ~494 `with db.lock` call sites for ones that catch broad exceptions.
2. **Make the lock fair, or enforce a yield, centrally (high).** The sweep fix was a per-site pause. Python gives no ordering guarantee (section 2), so any other loop that releases and re-takes the lock can starve the loop thread again. Options: a ticket/FIFO wrapper inside `TrackedRLock` (acquire a small `threading.Lock`-protected ticket queue before the real RLock), or a helper such as `db.yield_to_waiters()` that batch loops call between batches. Prefer the helper first, since it is small and testable. Grep for background loops that call `with db.lock` in a `while` loop (sweeps, scans) and adopt it.
3. **Keep the event loop off the lock (high, audit).** The event loop takes `db.lock` on its own thread. List the `async def` handlers that call database methods directly and convert the hot ones to `def` endpoints or `await asyncio.to_thread(...)`. FastAPI and Starlette run `def` endpoints in a 40-token pool (section 3), so also keep the number of handlers that can block on the lock bounded. `slow_summary()` in `db_lock.py` already ranks the code that holds the lock longest, so use it to choose which handlers to move first.
4. **Move `compact()` and TRUNCATE checkpoints off the shared lock window (medium).** `compact()` in `db_maintenance.py` holds `db.lock` for the entire `VACUUM`. `VACUUM` needs the single writer for its whole run, so it cannot be made concurrent. It can be made visible: check `_blocking_jobs` as now, surface a "database busy" state in the UI, and acquire with a timeout (priority 1). `run_once()` uses `wal_checkpoint(TRUNCATE)`, which blocks writers and waits on readers (section 1.3). Prefer `PASSIVE` for the routine pass and keep `TRUNCATE` for when the WAL exceeds `WAL_TRUNCATE_ABOVE_BYTES`, taking it with a timeout and inspecting the returned first column (1 means blocked).
5. **Close the read-snapshot hole in `reading()` (medium).** `reading()` returns a thread-local connection that lives for the life of the thread, wrapped in `_ReadConnection`. If a caller leaves a cursor un-exhausted or a transaction open, that connection pins an old snapshot and blocks checkpoint progress and WAL reset (section 1.3). Check (I did not read `_ReadConnection`) that it fetches fully or closes cursors on exit. Add a periodic `PRAGMA wal_checkpoint(NOOP)` reading (WAL size) to the maintenance log to detect starvation. Each pool thread gets its own read connection per slot, so up to about 40 can exist; each one is a potential snapshot pin.
6. **Review implicit transactions on the write connection (medium).** `database.py` uses Python's default legacy transaction control (the `sqlite3.connect` call sets no `isolation_level` or `autocommit`), so an `execute("UPDATE ...")` after a SELECT can open a DEFERRED transaction. Because every writer is serialised by `db.lock` on a single connection, the upgrade deadlock in section 1.5 cannot occur between Archive X's own threads. It can occur if a second process or a separate connection (for example a maintenance or recovery tool) writes the same file, and `_begin_immediate_locked` handles the explicit case already. Document that invariant in `db_lock.py` and use `BEGIN IMMEDIATE` for any new connection that writes.
7. **Consider a single writer thread for long background jobs (later, larger change).** The ~494 lock sites make a full writer-queue migration expensive. Introduce it only for the heaviest producers (sweeps, scans, event-log flush): they enqueue batches to one writer thread and the lock is no longer taken by the loop thread for them. This is the cleanest long-term fix to the event-loop-versus-job fairness problem, but only after priorities 1 to 3 are in and measured with `slow_summary()`.
8. **Leave `wal_autocheckpoint` at default unless measured (low).** The SQLite docs say the 1000-page default "seems to work well" for workstations (https://www.sqlite.org/wal.html). Archive X is a desktop app, so tuning is a speculative change. Log WAL size first.

Open item, not verified: the exact list of `async def` handlers and background loops that take `db.lock` was not enumerated in this research pass. Priorities 2 and 3 start with that grep.
