## Writing

rename: Creating or resizing an image
| Creating a `monolithicSparse` image | Supported | Unreleased (#195) | | `tests/cli/test-create.sh` |
| Resizing a `monolithicSparse` image | Supported | Unreleased (#199) | | `tests/cli/test-resize.sh` |
| Shrinking over allocated grains in the removed tail | Refused without changing the image | Unreleased (#199) | | `tests/cli/test-resize.sh` |

## Interfaces

rename: `img.vmdk` `create`, `resize`, `set`
| `img.vmdk` `create` (`--features cli`) | Supported | Unreleased (#195) | | `tests/cli/test-create.sh` |
| `img.vmdk` `resize` (`--features cli`) | Supported | Unreleased (#199) | | `tests/cli/test-resize.sh` |
| `img.vmdk` `set dirty true\|false` (`--features cli`) | Supported | Unreleased (#198) | | `tests/cli/test-set.sh` |
| `img.vmdk` `set backing` | Not supported (`not implemented`, exit 3) | 0.4.0 | | `tests/cli/test-unsupported.sh` |
