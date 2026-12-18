## Writing

rename: Creating or resizing an image
| Creating a `monolithicSparse` image | Supported | Unreleased (#195) | | `tests/cli/test-create.sh` |
| Resizing an image | Not supported | | | `tests/cli/test-unsupported.sh` |

## Interfaces

rename: `img.vmdk` `create`, `resize`, `set`
| `img.vmdk` `create` (`--features cli`) | Supported | Unreleased (#195) | | `tests/cli/test-create.sh` |
| `img.vmdk` `resize`, `set` | Not supported (`not implemented`, exit 3) | 0.4.0 | | `tests/cli/test-unsupported.sh` |
