# The guest journal

A VM's journal lists what was done in its guest through qarax, in order: the
commands run, the files written, the signals sent, and the snapshots the VM was
restored from. It answers what an agent did in its VM, and which of its calls a
fork or a snapshot holds the effects of.

```bash
qarax vm journal my-vm              # the first 100 steps
qarax vm journal my-vm --after 41   # those after step 41
```

`GET /v1/vms/{id}/journal` returns the same, in pages, with all that is kept of
each call.

## Steps

Each call that changes the guest is a step. The control plane numbers and stores
it before the call goes to the guest, and doesn't make a call it can't store, so
no call that reached the guest is missing. Reads (a file, a process, its output)
are not steps, nor is a call refused before it went out, such as an invalid
command.

| Call | Kept of it | Outcome |
|---|---|---|
| exec | `argv`, `cwd`, `user`, the names of the `env` variables, the size of `stdin`, `kill_after_secs` | `running`, or `exited` with the exit code |
| file write | path, mode | `written`, with the size and SHA-256 |
| signal | process, signal | `done` |
| restore | the snapshot, and its step | `done` |

- **Secrets:** the values of `env` variables, `stdin` and the contents of files
  are not kept. `argv` is, as given: don't pass secrets in it.
- **Failures:** a call that failed is `failed`, with why. The guest may have acted
  on it all the same, when only its answer was lost.
- **Commands that run on:** a command still running when its exec returns is
  `running` until someone gets its process (`GET .../processes/{id}`) after it
  exited.
- **Callers that go away:** a call goes on without its caller, and its step gets
  its outcome. A file write whose body breaks off fails, and leaves the file as it
  was.
- `pending`: the call hasn't returned. It stays so if the control plane stops
  during it.

A restore undoes the steps after its snapshot's, up to itself. They stay in the
journal, since they did happen.

## Forks and snapshots

A fork's journal starts with copies of its source's steps, up to the last that
had returned when it was forked (`forked_at_step`), and its own go on from there.
It keeps them once its source is deleted. A fork from a snapshot has those up to
the snapshot's step: to be able to go back to a step, snapshot the VM after it,
and [fork it from there](VM_FORKING.md#forking-from-a-snapshot).

A snapshot's `journal_step` is the last step that had returned when it was taken.
A call being made when a VM is forked or snapshotted may or may not have taken
effect in the fork or the snapshot.

The members of a forking pool start with their seed's journal. They continue from
the seed's first fork, though (see
[VM_FORKING.md](VM_FORKING.md#a-seeds-snapshot)), so a call made to the seed after
that is in their journal without having had an effect in them. Seeds aren't handed
out, so nothing calls them unless you do.

## What isn't in it

- What changes the guest without a call through qarax: an SSH session, a program
  that runs on its own, a reboot. Starts and stops are in the audit log.
- Replay. Running a step again is a new step, and may turn out another way.

The journal is deleted with its VM.
