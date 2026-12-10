# kprint GitHub Actions

After checkout, use one of:

| Task                    | Latest                         | Stay on v1                        |
| ----------------------- | ------------------------------ | --------------------------------- |
| Install and add to PATH | `kjanat/kprint@action/install` | `kjanat/kprint@action/v1/install` |
| Format                  | `kjanat/kprint@action/fmt`     | `kjanat/kprint@action/v1/fmt`     |
| Check formatting        | `kjanat/kprint@action/check`   | `kjanat/kprint@action/v1/check`   |

```yaml
- uses: kjanat/kprint@action/v1/check
  with:
    version: 0.65.0
    working-directory: frontend
    args: '["src"]'
```

All three run on Node 24 and install the CLI from public release assets after checking SHA-256. No token, npm install, or GitHub API calls. The CLI defaults to `latest`; `version` selects an exact CLI release, independently of the action ref. The `version` and `bin` outputs give the resolved CLI version and executable path. Linux and macOS use `unzip`; Windows uses its built-in `tar.exe`. Supported architectures: x64 and arm64.

## Release an action

Bump its line in [`deployment/action/versions.txt`](https://github.com/kjanat/kprint/blob/master/deployment/action/versions.txt) on master. After smoke tests, CI publishes the exact tag (e.g. `action/v1.0.0/check`) and advances the applicable major/latest aliases. The tags point to four-file snapshots whose parent is the source commit on master. Exact tags never move. CLI releases are unaffected.
