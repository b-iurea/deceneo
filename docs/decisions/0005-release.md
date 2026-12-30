# 0005 — Releases and the installer

**Date:** 29 December 2026 · **Status:** accepted

## What was chosen

- **An archive and a script**, no `.deb`: one way for every distribution with systemd. Only `x86_64`.
- **`install.sh` only fetches and checks.** All that changes a machine is in `deceneo-setup`, which is in the archive whose hash was checked and stays on the machine. The body is in functions called on the last line, so half a script does nothing.
- **A directory for each version, and links.** An update changes one link, and going back is the same change. The name of a directory holds a hash of what is in it: a damaged copy is noticed and made again, and an installation made by hand becomes a version like the others.
- **A first installation is all or nothing.** Each thing is noted on the disk before it is made. If the end is not reached, all of it goes: at once, or after a power cut at the next run, which says what goes and asks.
- **The notes of an interruption are a hint, never an order.** They may be found weeks later. What works stays and the notes are dropped; the rest is said and asked first. For keys, settings and a database `--yes` is not enough: `--start-over` is. A database that is replaced is kept, with the date in its name.
- **An update looks at whether it works** before it calls itself done: each service has to run the new program, answer, and still be the same process some seconds later. The database is copied while the gateway is stopped, because an older version refuses one with a newer schema.
- **The rest is refused.** What the installer does not recognise it does not repair: it says what it found and changes nothing.
- **An authority on the gateway by default.** It is weaker than one on another computer. With a second computer in the way most people would not finish, or would copy the key about. The other way stays, and the command says so at its end.
- **One file for a node, copied by the person.** Enrolment over the network needs a port that gives keys to who has none yet: not in this version.
- **The node is prepared in two runs**, because llama-swap belongs to somebody else and is changed only by them.

## Making a release

1. `scripts/check.sh`, `scripts/check-deploy.sh`, `scripts/package.sh` (which wants `deploy/` committed), `scripts/check-install.sh`. The last one is not among the automatic checks: it wants machines with systemd in containers.
2. The version is in `Cargo.toml` and in `released` of `deploy/setup/install.sh`: `scripts/package.sh` stops if they differ. The tests of the installer name it too.
3. The tag `vX.Y.Z` starts `.github/workflows/release.yml`, which leaves a **draft**. A person looks at the files and publishes it: from then on `releases/latest` is that one.
