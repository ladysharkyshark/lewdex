# vaultfile

Pornvault's on-disk format: checksummed **snapshot** files and append-only
**log** files of [serde] values, encoded with [postcard].

```text
snapshot  [header 16 B][body ............................][check u64]
log       [header 16 B][len|body|check][len|body|check]...
```

* Every file starts with a 16-byte header: an 8-byte magic naming the store,
  the container revision, the container type and the store's schema version.
  A file from another store, version or container is refused with a typed
  error.
* A snapshot is checked as a whole (XXH3-64) and replaced atomically.
* A log's frames are checked one by one (low half of XXH3-64), so a crash in
  the middle of an append loses that append and nothing before it.
* A journal pairs a snapshot of every record with a log of changes since,
  and folds the log into a new snapshot once it outgrows it.

The byte-level specification is the crate documentation (`cargo doc -p
vaultfile --open`, section *Format*).

```rust
use serde::{Deserialize, Serialize};
use vaultfile::{Store, log};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Seen {
    id: [u8; 16],
    at_ns: i64,
}

const SEEN: Store = Store::new(*b"PVSEEN\0\0", 1);

# fn main() -> Result<(), vaultfile::Error> {
let dir = tempfile::tempdir()?;
let path = dir.path().join("seen");

let mut log = log::open::<Seen>(&path, &SEEN, vaultfile::PRIVATE)?.appender;
log.push_all(&[Seen { id: [1; 16], at_ns: 10 }, Seen { id: [2; 16], at_ns: 20 }])?;
drop(log);

let seen = log::open::<Seen>(&path, &SEEN, vaultfile::PRIVATE)?.entries;
assert_eq!(seen.len(), 2);
# Ok(())
# }
```

## Tests, benchmarks, fuzzing

```sh
cargo test -p vaultfile
cargo bench -p vaultfile        # compare with the same run on main
nix develop .#nightly -c cargo fuzz run vaultfile_decode   # from the repository root
```

The benchmarks exist to catch regressions, not to tune: run them on `main`
and on a branch and compare.

[serde]: https://serde.rs
[postcard]: https://postcard.jamesmunns.com/wire-format
