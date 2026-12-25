# Verifying, and who wrote a message

[Back to the README](../README.md)

```sh
vena devices            # yours, and which of them are verified
vena verify             # compare emoji with your other device
vena verify @friend:example.org
vena verify --wait      # the other side starts
vena verify --qr        # show a QR code for the other device to scan
vena verify --scan      # read the other device's QR code from a screenshot
vena sign-out --device ABCDEFGHIJ
```

It works in the TUI as well, with `/verify`. Agents cannot do it: whoever says the emoji match vouches for it.


## Who can read, and who wrote it

Vena shares message keys only with devices that their owner has verified (cross-signing, [MSC4153](https://github.com/matrix-org/matrix-spec-proposals/pull/4153)). So a fresh login has to be verified before it can send encrypted messages; until then sending fails with `device_not_verified`:

- `vena recover` with the recovery key, or `vena verify` with another device of yours.
- The very first device of an account is verified from the start.
- With neither key nor device, `vena create-recovery --reset` starts a new identity. Others see that yours changed, and old encrypted messages stay locked.
- `vena key-sharing all` sends regardless and shares keys with every device, also ones nobody vouches for. `vena key-sharing signed` goes back.

A message in an encrypted room that cannot be traced to a verified device of its sender is shown, but marked: in the TUI and in `--human` output with a warning before the text, in JSON with

```json
"unverified": { "code": "unsigned_device", "warning": "Sent from a device that its owner has not verified. Someone else may be writing." }
```

| `code` | |
|---|---|
| `unsigned_device`, `unknown_device` | The device is not verified by its owner, or not known (any more) |
| `identity_changed` | The sender has another encryption identity than before. After checking with them, `vena trust @user:server` accepts it |
| `not_encrypted` | It came without encryption, so the server could have written it |
| `wrong_sender` | The device belongs to somebody else |
| `unproven` | Its key came from the key backup or was passed on. Usual for old messages after `recover`, and only a small mark in the TUI |

An edit counts like a message. Reactions, room names and topics are never encrypted in Matrix and carry no mark. Live events have `proven` on each of them: false for whatever would be marked, for reactions, for messages that cannot be decrypted, and for everything in rooms without encryption.

A message that cannot be decrypted is only a placeholder of the type `undecryptable`, with `withheld` where the sender gave a reason. Whatever else the server says about it is left out, because nobody vouches for it.

With `--verified-only`, `event` treats a message as `messages` does: an edit nobody vouches for is taken out and counted in `left_out`, and `raw` comes without `unsigned`, which the server writes.
