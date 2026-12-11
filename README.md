# fellowship-index

The file index behind FellowshipOS's file search: a small service, one per
person and run as that person, that keeps a list of their files in SQLite and
keeps it current, so Strider finds files as you type.

The plan is fellowship-desktop's `docs/file-index-plan.md`; this is its M2.

- `crates/fellowship-index`: scanning, watching (inotify) and searching.
- `crates/fellowship-indexd`: the service, `org.fellowship.Index1` on the
  session bus, with its systemd user unit in `data/`.

## What it promises

- **Search never quietly misses a file.** Each answer lists the folders under
  the searched one that the index doesn't cover (left out, hidden, another
  drive or share, changed while indexing waited); the caller searches those
  itself.
- **Two lanes.** Changes are indexed at once; scanning and catching up run at
  the lowest priority, and after the first scan within a quarter of one
  processor.
- **The battery rule.** At 20% only new names are kept; the rest waits until
  the battery is above 35%. Index Now overrides it until caught up.
- **Private.** The index is in `~/.cache/fellowship-index`, readable only by
  its owner, and nothing is logged that names a file, a folder or a search.

## Running it from here

```sh
cargo test
dbus-run-session -- sh -c 'target/debug/fellowship-indexd & sleep 1; \
  gdbus call --session -d org.fellowship.Index1 -o /org/fellowship/Index1 -m org.fellowship.Index1.Status'
```

`gdbus` can't send the folder `Search` takes (bytes); use a client such as
Python's `Gio`.
