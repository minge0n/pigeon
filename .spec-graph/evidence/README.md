# Evidence

Raw outputs of the `qa` commands of resolved `TSK` and `PHS` entities. Each file is named after the
entity it belongs to, and the entity's `qa[].evidence` field points to it.

This repository is public, so every file here is redacted before it is committed (`XCT-006`):

| Placeholder | Stands for |
| --- | --- |
| `<repo>` | The absolute path of the local checkout |
| `<home>` | The home folder of the person who ran the command |
| `<signing-identity-sha1>` | The SHA-1 of the codesigning certificate |
| `<redacted>` | A certificate subject or an Apple team id |
| `<bundle-id>` | The bundle identifier of the build that was measured |

Nothing else is changed. Save new evidence the same way.
