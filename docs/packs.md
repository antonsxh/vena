# Stickers and custom emoji

[Back to the README](../README.md)

```sh
vena packs "Team"                             # what you can send there
vena send-sticker "Team" shipit
vena send "Team" "done :party:" --emoji party
vena react "Team" '$event' party --custom
```

These are image packs ([MSC2545](https://github.com/matrix-org/matrix-spec-proposals/pull/2545)): of the room, the spaces around it, your account, or enabled everywhere. To make some:

```sh
vena pack-create "Team" "Release cats"        # in a room, if you may change its settings
vena pack-add "Release cats" shipit cat.png
vena pack-add user wave wave.png              # in your account's own pack
vena pack-enable "Release cats"               # offer it in all your rooms; --stop ends that
```

Images in packs are not encrypted, so the server can see them, and see which are in use. Vena writes room packs under the name the specification settled on, and reads and updates the older `im.ponies` ones of other clients. Clients that know only the older name do not see packs made here. In messages, custom emoji are shown as `:name:`, not drawn.
