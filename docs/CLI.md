# CLI 与交互式 REPL

`unionid cli` 可以连接 TCP 服务，也可以通过 `--memory` 或 `--db <path>` 直接使用本地 Engine。文件和重定向 stdin 会作为一个原子脚本执行；终端输入进入带历史、补全和多行状态提示的 REPL。

`.unid` 是 Unionid 源文件（schema、query、migration）的规范后缀；`.uid` 在兼容窗口内仍被接受，但 stderr 会输出 `uses the deprecated .uid extension; rename it to .unid`。迁移与兼容期限见 [UPGRADING.md](UPGRADING.md)。

```bash
unionid cli --memory
unionid cli --db app.redb
unionid cli --db app.redb --read-only
unionid cli --addr 127.0.0.1:7878
unionid server --db app.redb --http-addr 127.0.0.1:7879
```

## Agent 与工具接入 / Agent and tool integration

`unionid agent --format json` 输出 version 1 机器可读能力清单：稳定的命令与用法、protocol/stream/storage 版本、错误契约字段（`code`/`message`/`span`/`constraint`/`hint`）、完整错误码词汇表、constraint 分类及其 hint、退出码分类，以及推荐的“读 schema → 生成 → 校验 → 执行”工作流。`unionid agent`（不带 `--format`）输出同一清单的 Markdown 版本。命令只读、离线，不打开数据库，适合 AI agent、编辑器插件或 CI 在调用前发现接口。

`unionid agent --format json` prints a version 1 machine-readable capability manifest: stable commands and usage, protocol/stream/storage versions, the error-contract fields (`code`/`message`/`span`/`constraint`/`hint`), the full error-code vocabulary, constraint classes with their hints, exit-code categories, and the recommended read-schema → generate → validate → execute workflow. `unionid agent` (without `--format`) prints the same manifest as Markdown. The command is read-only, offline, and never opens a database, so agents, editor plugins, and CI can discover the surface before calling it.

## 项目初始化 / Project initialization

`init` 与 `project check` 从 v0.6.0 起提供。通过 crates.io、原生 release archive 或源码构建取得二进制后，都可以在不存在或空目录中执行同一条最小 ADT 项目链路；前两种入口不需要 clone 源码仓库。完整安装命令、预期结果与备份还原见 [GETTING_STARTED.md](GETTING_STARTED.md)：

`init` and `project check` are available from v0.6.0. A binary installed from crates.io, extracted from a native release archive, or built from source follows the same minimal ADT project journey in a missing or empty directory; the first two entries require no repository checkout. See [GETTING_STARTED.md](GETTING_STARTED.md) for complete installation commands, expected results, backup, and restore:

```bash
cargo install unionid --locked
unionid init tasks
cd tasks
unionid project check --dir .
unionid migration apply --db data/tasks.redb --dir migrations
unionid run --db data/tasks.redb --file seed.unid
unionid run --db data/tasks.redb --file queries/list_running.unid
unionid doctor --db data/tasks.redb
unionid check --db data/tasks.redb
```

骨架包含规范格式的 `schema.unid`、`migrations/0001_initial.unid`、`seed.unid`、一个直接匹配 enum variant 的 typed query，以及简短双语 README。`init` 会在写入前验证内置 schema、migration、seed 和 query；非空目录、普通文件或路径冲突会明确失败，已有内容保持不变。该命令只创建显式目录中的文件，不搜索工作目录、不创建项目 manifest，也不隐式创建数据库。

The scaffold contains canonical `schema.unid`, `migrations/0001_initial.unid`, `seed.unid`, a typed query that matches an enum variant directly, and a short bilingual README. Before writing, `init` validates its built-in schema, migration, seed, and query. A non-empty directory, regular file, or path conflict fails explicitly and leaves existing content unchanged. The command only creates files under the explicit destination; it performs no working-directory discovery, creates no project manifest, and does not create a database implicitly.

`project check --dir <directory>` 按固定顺序检查 `schema.unid`、`migrations/` 和 `queries/`。它要求源码采用规范格式，验证 migration 历史最终得到声明式 schema，并在同一 schema 上绑定每个 query。命令不搜索父目录、不执行 seed，也不打开或创建数据库。检查最多读取 256 个源码文件、512 个目录项和 16 层 query 目录；单文件沿用 1 MiB 源码限制，项目源码合计不超过 8 MiB。`--format json` 返回 version 1 报告，错误只携带相对路径、稳定错误码和可用时的源码 span。

`project check --dir <directory>` validates `schema.unid`, `migrations/`, and `queries/` in that fixed order. It requires canonical formatting, proves that the migration history reaches the declarative schema, and binds every query against that schema. It never searches parent directories, executes seed data, or opens or creates a database. A check reads at most 256 source files, 512 directory entries, and 16 query-directory levels; each file retains the 1 MiB source limit and total project source is capped at 8 MiB. `--format json` emits a version-1 report whose errors contain only a relative path, stable error code, and source span.

Use `project check` for source contracts before a database exists. Use `doctor --db` for a non-mutating compatibility summary from a private copy of an existing database. Use `check --db` when the original database is offline and must pass full physical and logical integrity checks.

数据库创建前用 `project check` 检查源码契约；已有数据库的非修改兼容性摘要用 `doctor --db`；需要对离线原数据库执行完整物理与逻辑完整性检查时用 `check --db`。

## 内置文档 / Bundled documentation

`unionid docs` 是安装后可离线使用、与当前二进制版本匹配的文档入口。目录按 `learn`、`language`、`application`、`lifecycle`、`integration` 和 `operations` 分类；默认输出全部主题，也可筛选类别。`show` 输出带版本 front matter 的完整 Markdown，`--format json` 返回适合工具读取的 version 1 object。

`unionid docs` is an offline, version-matched documentation entry point available after installation. The catalog groups topics into `learn`, `language`, `application`, `lifecycle`, `integration`, and `operations`. It lists every topic by default and can filter one category. `show` emits complete Markdown with version front matter; `--format json` returns a tool-readable version-1 object.

```bash
unionid docs
unionid docs list --category language
unionid docs list --format json
unionid docs show getting-started
unionid docs show query
unionid docs show migrations --format json
```

目录只包含面向使用者且适合与二进制一起发布的文档；开发历史、benchmark 原始数据、RFC 和路线图仍留在源码仓库。未知主题会提示运行 `unionid docs list`，不会访问网络或打开数据库。

The catalog includes user-facing material suitable for shipping with the binary. Development history, raw benchmark data, RFCs, and the roadmap remain in the source repository. An unknown topic points back to `unionid docs list`; no docs command accesses the network or opens a database.

## LLM 查询上下文 / Query context for LLMs

`docs query` 把与当前二进制版本匹配的紧凑查询语言参考和可运行示例直接写到 stdout，不访问网络，也不打开数据库。它是面向生成工具的专用 bundle；人阅读完整语法时可用 `docs show query`。默认 Markdown 带稳定 front matter，可直接加入 LLM prompt；`--format json` 返回 version 1 object，将 `reference` 与 `examples` 分开：

`docs query` writes a compact query-language reference and runnable examples matched to the current binary directly to stdout. It is the dedicated bundle for generation tools; human readers can use `docs show query` for the full syntax. It does not use the network or open a database. The default Markdown has stable front matter and can be placed directly in an LLM prompt. `--format json` emits a version-1 object with separate `reference` and `examples` fields:

```bash
unionid docs query > unionid-query-context.md
unionid docs query --format json > unionid-query-context.json
```

JSON 顶层字段为 `schema_version`、`software_version`、`language_version`、`topic`、`reference` 和 `examples`。每个 example 包含稳定的 `name`、英文 `description` 和规范化、可执行的 `source`。version 1 可以增加字段，但不会更改或删除这些字段的含义。

The JSON top-level fields are `schema_version`, `software_version`, `language_version`, `topic`, `reference`, and `examples`. Every example has a stable `name`, an English `description`, and canonical executable `source`. Version 1 may add fields but will not change or remove the meaning of these fields.

内置文档有意不猜测用户 schema。给 LLM 生成真实查询时，应同时提供 exact schema，再用静态 binder 检查结果：

The bundled document intentionally does not guess the user's schema. Supply the exact schema when asking an LLM for a real query, then validate the result with the static binder:

```bash
unionid schema print --db app.redb --format json > schema.json
unionid query describe --db app.redb --file generated-query.unid
unionid fmt --file generated-query.unid --check
```

该能力的版本化内容见 [LLM_QUERY.md](LLM_QUERY.md)，内置示例也以普通 `.unid` 文件保存在 [`examples/llm`](../examples/llm)，因此 release archive、源码 checkout 和安装后的 CLI 使用同一份语义。

The versioned source is [LLM_QUERY.md](LLM_QUERY.md), and the bundled examples are ordinary `.unid` files under [`examples/llm`](../examples/llm). Release archives, source checkouts, and the installed CLI therefore expose the same semantics.

## 版本与部署诊断

部署脚本不需要解析面向人的句子。`version` 报告当前二进制及它明确支持的协议、存储和 codec；`doctor` 还可检查一个已经存在的数据库：

```bash
unionid version --format json
unionid doctor --format json
unionid doctor --db app.redb --format json
```

`version` 的 version 1 JSON 形态如下。未来版本可以增加字段，但不会改变或删除当前字段的含义；v0.9.1 的精确能力值同时固定在包内 [`release/contract.json`](../release/contract.json)：

```json
{"schema_version":1,"software_version":"0.9.1","target":"aarch64-apple-darwin","protocol_versions":[1,2],"stream_protocol_versions":[1],"readable_storage_formats":[1,2,3,4,5,6,7],"readable_backup_formats":[1,2,3,4],"current_storage":{"format":6,"catalog_codec":4,"value_codec":2,"index_key_codec":3,"migration_codec":1,"receipt_codec":2,"maintenance_codec":1,"journal_codec":0,"backup_codec":4}}
```

`doctor` 成功结果增加 `ok`，并把同一个版本对象放在 `version`。指定 `--db` 后还会返回 `database.storage`、`storage_versions`、`read_only`、schema identity、migration 边界和 table/type 数量；不返回数据库路径、schema 源码、表名或类型名。未指定数据库时省略 `database`：

```json
{"schema_version":1,"ok":true,"version":{"schema_version":1,"software_version":"0.9.1","target":"aarch64-apple-darwin","protocol_versions":[1,2],"stream_protocol_versions":[1],"readable_storage_formats":[1,2,3,4,5,6,7],"readable_backup_formats":[1,2,3,4],"current_storage":{"format":6,"catalog_codec":4,"value_codec":2,"index_key_codec":3,"migration_codec":1,"receipt_codec":2,"maintenance_codec":1,"journal_codec":0,"backup_codec":4}}}
```

`doctor --db` 要求路径已经存在且是文件。为避免 redb 的打开恢复改变原文件，它只读取一个权限受限的临时字节副本；不会创建、修复、升级或锁定请求的数据库，退出时删除副本。应对静止数据库或一致备份运行它；若源文件在复制时仍有写入，诊断结果不应作为一致快照。需要证明原文件自身可完整打开时使用 `check --db`。

## 离线文件压缩 / Offline file compaction

先停止持有数据库的 server 或本地进程，并创建、验证逻辑备份。确认 `migration status` 没有 unfinished maintenance 后运行：

```bash
unionid backup --db app.redb --output before-compact.backup.json
unionid compact --db app.redb
unionid compact --db app.redb --format json
```

`compact` 对现有 redb 文件执行原地物理空间回收，并自动完成压缩前后完整检查和身份比较。plain 输出包含 changed/native no-op/fast no-op、proof 状态、压缩前后与回收字节、schema、sequence、storage format 和 codecs；JSON 使用 version 2 `StorageCompaction`，增加 `fast_no_op` 和 `proof_persisted`。完整压缩成功并完成后验验证后，会原子写入相邻的 `<database>.unionid-compact-proof.json`。下一次打开同一实例、sequence、schema、codec 和文件身份时直接返回 fast no-op，不再运行完整 check、逐行身份扫描、native compact 或重开。proof 使用数据库 secret 的 HMAC，缺失、损坏、被篡改或不匹配时只会退回完整压缩；它是可删除的优化缓存，不属于数据库、backup 或 restore 的正确性边界。`after_bytes` 是 native compact 后重开得到的 durable 大小，`changed` 只在文件实际变小时为 true。真实收益见 [compact 证据](benchmarks/compaction-2026-09-11.md)（100k 约 744.84→219.18 MiB）。命令本身就是执行授权，不再要求交互确认。数据库仍被占用时返回 `E_BUSY`，存在 migration generation 时返回 `E_MAINTENANCE_REQUIRED`，不存在的路径返回 `E_CONFIG` 且不会创建文件。

该操作同步遍历完整数据多次，耗时随数据库增长，并需要 redb 搬页和同步提交所需的维护窗口与磁盘余量。generation reclaim 只删除旧逻辑 key，不保证文件缩小；`compact` 才处理底层页面。原生压缩开始内部提交后不能安全取消。若 Ctrl-C、进程退出、I/O 错误或 `E_STORAGE_REOPEN_REQUIRED` 使结果不确定，应重新打开并运行 `unionid check --db app.redb`，不能只凭文件变小判断成功。首版仅提供本地离线 CLI，不通过 TCP、HTTP、query language 或 ConcurrentEngine 暴露。

Stop the server or other local owner first, retain a verified logical backup, and resolve every unfinished migration before running `compact`. The command compacts the existing redb file in place, performs complete checks and identity comparison before and after native compaction, and returns exact byte counts plus schema and storage identity. Plain output distinguishes changed, native no-op, and fast no-op results. Version-2 JSON adds `fast_no_op` and `proof_persisted`. After a complete verified run, unionid atomically publishes `<database>.unionid-compact-proof.json`. A later invocation skips the checks, row scan, native compact, and reopen only when the authenticated database instance, sequence, schema, codec, and file identity still match. A missing, corrupt, tampered, or mismatched proof conservatively runs the complete path. The proof is a disposable optimization cache and is not part of database, backup, or restore correctness. An occupied database returns `E_BUSY`, unfinished migration maintenance returns `E_MAINTENANCE_REQUIRED`, and a missing path returns `E_CONFIG` without creating a file. See the [compaction evidence](benchmarks/compaction-2026-09-11.md) (100k about 744.84 to 219.18 MiB). A complete run may scan the database several times and requires a maintenance window and disk headroom. After interruption or an uncertain storage result, reopen the database and run `check`; file-size reduction alone is not proof of success.

## Schema 与 Rust 绑定 / Schema and Rust bindings

`schema check --file <schema.unid>` 校验声明式 schema 并输出规范形式，`schema print --db <db.redb>` 输出数据库内保存的 schema。`schema rust` 从 schema 文件或已有数据库生成 Rust `struct`/`enum` 绑定，类型映射与递归 boxing 规则见 [RFC 0012](rfc/0012-schema-rust-bindings.md)：

```bash
unionid schema rust --file schema.unid
unionid schema rust --db app.redb --output src/schema.rs
```

生成结果只依赖 `serde` 与 `unionid::scalars`，字段名中的 Rust 关键字加 `_` 后缀；schema 文件仍只允许 type/table/index 声明，完整脚本会返回 `E_SCHEMA`。

`schema check --file <schema.unid>` validates a declarative schema and prints its normalized form, and `schema print --db <db.redb>` prints the schema stored in a database. `schema rust` generates Rust `struct`/`enum` bindings from a schema file or an existing database; type mapping and recursion boxing follow RFC 0012. The output depends only on `serde` and `unionid::scalars`, Rust keyword field names get a `_` suffix, and schema files still accept only type/table/index declarations (a full script returns `E_SCHEMA`).

`schema describe` 输出 [RFC 0014](rfc/0014-portable-adt-contract.md) 的 portable JSON（当前生成默认值开发分支为 version 4，增加 sequences 和 table generated_defaults；versions 1–3 仍可读取，但旧版本不能携带其尚不支持的引用或生成策略），供查询绑定生成器和未来宿主语言 adapter 使用。文件模式从声明建立独立 catalog；数据库模式描述 live catalog 的逐字节私有副本，使 redb 的恢复 bookkeeping 不会改变请求的原文件，同时保留 migration 后的稳定 ID。ID 是十进制字符串且只在一个数据库 lineage 内有意义：

```bash
unionid schema describe --file schema.unid
unionid schema describe --db app.redb --output schema.contract.json
```

描述包含 schema identity、命名 ADT、递归 ref、精确标量约束、默认值/输入省略、表、主键和索引。它不会输出行、数据库 instance、cursor secret 或业务值。应用可通过 `PortableContract::validate_type` 使用与 prepared binding 相同的运行时校验；未知 variant 明确失败。

`schema describe` emits the RFC 0014 portable JSON (version 4 in generated-default development adds sequences and table generated defaults; versions 1–3 remain readable but cannot carry constraints or policies unsupported by that version), used by query-binding generators and future host-language adapters. File mode creates an independent catalog from declarations, while database mode describes a private byte-for-byte copy of the live catalog so redb recovery bookkeeping cannot change the requested file; migration-stable IDs are preserved. IDs are decimal strings scoped to one database lineage. The description includes schema identity, named ADTs, recursive references, exact scalar constraints, defaults/omission, tables, keys, indexes, and typed references; it excludes rows, database instance identity, cursor secrets, and business values. `PortableContract::validate_type` reuses prepared-binding validation and fails explicitly on unknown variants.

### 静态查询描述 / Static query descriptions

`query describe` 使用当前 parser、binder 和 type IR，离线检查一个静态查询文件，并输出 [RFC 0015](rfc/0015-static-query-contract.md) 的 version 2 JSON。一个查询文件只包含一个 prepared operation；schema 文件仍只接受声明：

```bash
unionid query describe --schema schema.unid --file queries/find_task.unid
unionid query describe --db app.redb --file queries/find_task.unid
unionid query describe --schema schema.unid --file queries/create_task.unid --output generated/create_task.json
```

`--schema` 适用于声明文件作为权威来源；`--db` 从数据库的私有副本读取 live catalog，保留 migration 建立的稳定 ID 和真实 revision/hash。两者必须且只能选择一个。输出包含 schema identity、规范化源码及其 SHA-256、operation、按名称排序的参数类型、结果字段类型、`none` / `exactly_one` / `at_most_one` / `many` cardinality，以及是否返回 affected-row metadata。字段、payload、参数统一失败和非穷尽 match 会在离线绑定时失败并带源码 span。digest 忽略等价的空格/换行布局，但投影或语义变化会改变 digest；运行时仍由 `PreparedQuery` 精确核对 schema revision/hash。

`query describe` uses the runtime parser, binder, and type IR to validate one static query file offline and emit the RFC 0015 version-2 JSON contract. Choose exactly one catalog source: `--schema` for an authoritative declaration file or `--db` for a private copy of a live catalog that preserves migration-established IDs and its actual revision/hash. Output includes schema identity, canonical source and SHA-256 digest, operation, name-sorted parameter shapes, result field shapes, conservative cardinality, and affected-row metadata. Field, payload, parameter-unification, and match-coverage errors fail during offline binding with a source span. Equivalent layout has the same digest; projection or semantic changes do not. `PreparedQuery` still checks the exact schema revision/hash at runtime.

`query rust` 从同一契约生成一个可直接编译的 Rust 文件，其中包含 schema ADT、查询 `Params`、结果 row 和 Engine 调用函数。默认函数名取查询文件名，也可显式使用 `--name`。调用函数逐字段把参数转换为 typed `Value`，按 cardinality 返回 `T`、`Option<T>` 或 `Vec<T>`；mutation 同时返回 affected rows。它在 prepare 前核对生成时的 schema revision/hash，因此数据库漂移会明确返回 `E_SCHEMA_CHANGED`：

```bash
unionid query rust --schema schema.unid --file queries/find_task.unid --output generated/find_task.rs
unionid query rust --db app.redb --file queries/find_task.unid --output generated/find_task.rs
unionid query rust --schema schema.unid --file queries/create_task.unid --name create_task
unionid query rust --schema schema.unid --dir queries --output generated/queries.rs
unionid query rust --db app.redb --dir queries --output generated/queries.rs
```

`--dir` 会递归读取目录中的 `.unid` 文件（`.uid` 在兼容窗口内也接受并输出弃用提示）并一次生成 bundle。schema ADT 只生成一份，每个查询位于按相对路径命名的公开子 module 中，因此 mutation 参数和 query 结果共享同一份领域类型。文件按规范化相对路径排序；空目录、既不是 `.unid` 也不是 `.uid` 的路径、生成名称冲突或任一绑定错误都会使整个命令失败，且不会覆盖已有输出。目录模式不接受 `--name`。

`query rust` generates a directly compilable Rust file from the same contract, including schema ADTs, query `Params`, a result row, and an Engine call function. The function name defaults to the query file stem and can be set with `--name`. It converts each parameter to a typed `Value`, returns `T`, `Option<T>`, or `Vec<T>` according to cardinality, and includes affected rows for mutations. The call checks the generated schema revision/hash before prepare, so drift fails explicitly with `E_SCHEMA_CHANGED`.

`--dir` recursively reads `.unid` files (`.uid` remains accepted with a deprecation warning during the compatibility window) and emits one bundle. Schema ADTs appear once and every query lives in a public submodule named from its relative path, so mutation parameters and query results share the same domain types. Files are sorted by normalized relative path. An empty directory, a path that is neither `.unid` nor `.uid`, a generated-name collision, or any binding error fails the whole command without replacing an existing output. Directory mode does not accept `--name`.

## JSON 错误与退出码

支持 `--format json` 的非查询命令统一返回 version 1 错误 envelope，且只写 stdout：

```json
{"schema_version":1,"ok":false,"exit_code":5,"error":{"code":"E_IO","message":"open '<redacted>': No such file or directory (os error 2)"}}
```

错误可能增加 `error.span`。路径和引号包裹的输入会在该 envelope 中脱敏；参数解析错误使用固定提示，不回显参数。退出码是稳定的部署接口：

| 退出码 | 类别 | 典型情况 |
| --- | --- | --- |
| 0 | 成功 | 命令完成 |
| 1 | 未归类 | 未纳入下列稳定类别的内部错误 |
| 2 | 参数／配置 | CLI 参数无效、必要配置缺失 |
| 3 | 输入／schema | 语法、类型、schema 或查询错误 |
| 4 | 连接／占用 | TCP 连接、协议或数据库被占用 |
| 5 | 存储／不确定 | I/O、codec、backup 或提交结果不确定 |
| 6 | 完整性 | `check` 命令未通过，包括无法打开待检查文件 |

JSON 成功结果和错误只写 stdout，面向人的诊断只写 stderr。`run --format json` 和 `cli --format json` 为保持协议兼容，继续输出现有 `QueryResponse`，不会套入 CLI envelope；失败时仍使用上表的进程退出码。`--version` 保留 clap 的单行人类输出，自动化应使用显式的 `version --format json`。

查询失败时 CLI 可能向 stderr 追加一行 `hint:` 建议，例如空数据库先应用 migration、partial unique index 冲突时提示 predicate 只约束 true 行、`page` 排序需要唯一键。引擎生成的建议也随响应以可选 `error.hint` 返回（`E_CONSTRAINT` 还带 `error.constraint` 分类），JSON/TCP/HTTP 客户端和 AI agent 可直接读取，无需解析 stderr；`E_PAGE_SHAPE` 的 stderr fallback 是 CLI-only，不进入序列化响应。建议是附加诊断：不改变错误 code、message、退出码或外层 `QueryResponse` envelope 与既有字段；失败响应可以新增可选 `error.hint`，且不包含 literal、参数或业务数据。

`version --format json` 的 `stream_protocol_versions` 声明服务支持的独立 NDJSON 协议。当前 CLI query 命令仍等待完整 response，不把 partial stream 混入脚本输出；需要流式消费的应用使用 Rust `stream` API、TCP envelope 或 HTTP adapter。需要可靠续传时使用 bounded cursor page，不能把断开的 stream 行号当作 resume token。

持久幂等回执使用独立运维命令。prune 默认只预览，至少需要一个 cutoff，只有 `--confirm` 才删除：

```bash
unionid receipts status --db app.redb --format json
unionid receipts prune --db app.redb --through-sequence 1200 --max-receipts 500
unionid receipts prune --db app.redb --through-sequence 1200 --max-receipts 500 --confirm
```

无 cutoff、`max-receipts` 不在 1–1000，或存储／只读边界不允许操作时返回稳定错误和对应的分类退出码。清理后的 key 可以再次执行；命令不会按墙钟自动淘汰 receipt。

带 generation 的 format 6–11 schema migration 可以在进程退出后从 durable checkpoint 继续，并提供显式状态与清理命令：

```bash
unionid migration apply --db app.redb --dir migrations
unionid migration status --db app.redb --dir migrations --format json
unionid migration abort --db app.redb --format json
```

`status.maintenance` 仅在存在 shadow generation 时出现，包含 phase、generation、row/index 进度、逻辑字节和可执行 actions。Building、Ready 或 Aborting 状态保留旧数据查询，但阻止普通 mutation；再次 `apply` 相同 migration 会恢复，不匹配文件返回 `E_MAINTENANCE_CONFLICT`。`abort` 分批删除尚未切换的 target；Reclaimable 时只完成旧 source 清理，不回滚已应用 migration。没有 maintenance 时是成功的 no-op。完整恢复契约见 [MIGRATIONS.md](MIGRATIONS.md#版本化-runner)。

`run`、本地 `cli` 和 `server` 都支持 `--db <path> --read-only`。该模式只打开已经存在的 redb 文件；路径不存在会返回 `E_CONFIG`，不会创建空数据库。查询、`explain` 和 introspection 正常工作，任何包含 DDL、DML 或待应用 migration 的请求都在构造候选状态或 durable transaction 前以 `E_READ_ONLY` 整批拒绝。远程 `cli` 是否只读取决于服务端配置，客户端参数不能替代服务端边界。

REPL 使用 `unionid>` 开始新脚本，`..>` 表示语法还需继续，`ready>` 表示当前脚本完整。完整脚本在空行后提交；Ctrl-C 清空当前缓冲区，Ctrl-D 按当前完整性执行或报告未完成输入。

## Introspection

以下命令在 memory、redb 和 TCP 会话使用同一个类型化 introspection 快照：

| 命令 | 输出 |
| --- | --- |
| `.schema` | 可重新解析的规范 schema |
| `.tables` | 按名称排列的表 |
| `.types` | 按名称排列的命名类型 |
| `.storage` | storage mode、read-only 状态、schema revision/hash、migration 数量/head 与可选 maintenance 进度 |
| `.help` | 交互命令和提交方式 |
| `.quit` | 退出 |

前四个 introspection 命令也可以作为 `--query`、`--file` 或标准输入中的唯一命令执行，适合不进入交互界面就直接查看 redb 文件，也适合脚本和工具调用：

```bash
unionid cli --db app.redb --read-only --query .tables
unionid cli --db app.redb --read-only --query .schema
printf '.storage\n' | unionid cli --db app.redb --read-only --format json
unionid cli --addr 127.0.0.1:7878 --query .types
```

`.help` 和 `.quit` 只用于交互会话。单次 introspection 必须是输入中的完整内容，不能和查询脚本混写；`run` 继续只接受 Unionid 语言源码。

空 catalog 会明确显示 `(empty schema)`、`(no tables)` 或 `(no types)`。TCP introspection 是 version 1 JSON Lines 协议的一部分；旧 query 请求继续兼容。远端断开时，meta command 显示连接错误，Tab 仍可补全本地语言关键字。

## 补全

Tab 补全当前语言关键字、meta command，以及最近一次 introspection 得到的表、类型、字段和 sequence 名称。schema 成功变化后，REPL 会刷新 catalog 候选。补全只替换光标前的当前标识符，不提交或改写脚本；空 catalog 仍提供关键字和 meta command。

## 持久历史

交互历史默认写入 `$HOME/.unionid/history.jsonl`。可以指定路径或完全关闭：

```bash
unionid cli --memory --history ./local-history.jsonl
unionid cli --memory --no-history
```

历史使用 version 1 JSON Lines，每项保存一个已经提交的完整脚本。新文件在 Unix 上使用 `0600` 权限。默认持久化策略有意保守：DDL、DML、migration、包含注释、文本或数字字面量的查询都不写入文件；只读且不含这些内容的 pipeline、`.schema`、`.tables`、`.types`、`.storage` 和 `.help` 可以保存。带 `$name` 的查询源码可以保存，因为绑定值不在源码中。

历史文件限制为 8 MiB、10,000 项，每项仍受 1 MiB 源码限制。无效 JSON、未知版本、超限或违反安全策略的既有记录会禁用本次会话的持久历史，打印原因并保持原文件不变。运行中的行编辑历史仍可使用。

## 少标点脚本

类型、表和查询继续使用无分号的换行／缩进语法；复杂条件仅在需要表达优先级时使用括号。可执行示例：

```text
type Task =
  id int
  title text

table tasks Task
  key id

from tasks
filter id > 0
select {id, title}
take 10
```
