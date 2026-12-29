# 发布到 crates.io

- 包页面：https://crates.io/crates/hames

crates.io 上已发布的版本不可修改、不可覆盖，只能升版本号后重新发布。

`yank` 只是让旧版本不再被新项目选中。每次要发布新内容前，先改 `Cargo.toml` 里的 `version`。

## 前置条件

- crates.io 账号，邮箱已验证。
- API token 在 https://crates.io/settings/tokens 生成，权限勾选 `publish-new` 和 `publish-update`。
- 登录本机 cargo：

```bash
# 新版本 cargo 从 stdin 读 token，`cargo login <token>` 已废弃
cargo login
# 出现提示后粘贴 token 并回车，凭据保存在 ~/.cargo/credentials.toml
```

CI 等无交互环境用环境变量 `CARGO_REGISTRY_TOKEN`，不要把它写进仓库。

## 发布前检查

按顺序执行，全部通过再发布：

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo publish --dry-run
```

`--dry-run` 会打包、编译验证、检查 manifest，但不上传。工作区有未提交改动时它会拒绝，临时调试可以加 `--allow-dirty`，真正发布前保证工作区干净。

检查版本号没有被占用：到包页面看已有版本，或

```bash
curl -s https://crates.io/api/v1/crates/hames | grep -o '"num":"[^"]*"'
```

## 发布

```bash
cargo publish
```

上传后 cargo 会等待新版本在索引里可查，按提示可以 Ctrl-C 跳过等待，包已经发布成功。

## 发布后验证

```bash
cargo search hames
cargo install hames --version 0.1.0 --force
hames "hello" --faux
```

再看两个网页：包页面 https://crates.io/crates/hames ，文档 https://docs.rs/hames 。

## 常见问题

- `crate name already taken`：名字已被占用，换名。
- `crate version ... already uploaded`：这个版本号已存在，升 `version` 再发。
- 401 / 403：token 不存在、过期或缺少 `publish-new` / `publish-update` 权限，重新生成并 `cargo login`。
- `manifest has no documentation, homepage or repository`：仓库地址还没公开，暂时无害；有公开仓库后补 `repository` 字段。
- `explicit package.readme can be inferred`：cargo 规范化 manifest 时自动补了 `readme = "README.md"`，无害。
- 想撤回版本：`cargo yank --version 0.1.0`，反悔用 `cargo yank --undo --version 0.1.0`。

## 第一次发布的完整示例

```
% cargo login

warning: `cargo login <token>` is deprecated in favor of reading `<token>` from stdin
       Login token for `crates-io` saved

% cargo publish

    Updating crates.io index
warning: manifest has no documentation, homepage or repository
   Packaging hames v0.1.0 (/Users/fengyang/workspace/fengyang/ai/agent-sample)
   Packaged 16 files, 86.6KiB (29.1KiB compressed)
   Verifying hames v0.1.0 (/Users/fengyang/workspace/fengyang/ai/agent-sample)
   Compiling hames v0.1.0 (/Users/fengyang/workspace/fengyang/ai/agent-sample/target/package/hames-0.1.0)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.56s
   Uploading hames v0.1.0 (/Users/fengyang/workspace/fengyang/ai/agent-sample)
    Uploaded hames v0.1.0 to registry `crates-io`
note: waiting for hames v0.1.0 to be available at registry `crates-io`
   Published hames v0.1.0 at registry `crates-io`
```
