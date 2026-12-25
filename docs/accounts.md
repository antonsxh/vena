# Several accounts

[Back to the README](../README.md)

```sh
vena --account work login @me:work.example   # beside the main account
vena --account work rooms                    # any command, as that account
vena accounts                                # which there are
vena tui --account default --account work    # both in one window; Ctrl-O changes between them
```

`default` is the main account, the one you use without `--account`. `NAME=FOLDER` names one that is kept elsewhere, such as in a folder you used with `--home`. On Windows, [check the folder permissions](../README.md#where-things-are) first.

`vena mcp` and `vena serve` can serve several, too. Every tool then needs an `account`, every answer names the one it is from, and limits hold for the account they follow:

```sh
claude mcp add matrix -- vena mcp --account default --read-only --account work --room "#builds:work.example"
```

An option before the first of several accounts is refused, because it could be meant for any. An account without options has no limits, so check the summary that the server writes to standard error when it starts.
