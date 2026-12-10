# sessiond-hooks

`sessiond-hooks` launches and supervises a per-user session hook for every
eligible UID observed by `sessiond`. It can be used to start a per-user service
manager such as `dinit --user` or `runsvdir`.

## Configuration

```toml
on-start = "/usr/bin/dinit"

[restart]
on = "failure"
delay = 5
```
