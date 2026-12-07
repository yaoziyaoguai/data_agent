# 本地开发环境

当前已有可运行的本地合成平台候选，整体真实业务验收仍未收齐。验证环境为 macOS ARM64：Node / Rust / Python 在本机运行，MySQL / Milvus 在专用 Colima 实例运行。正式工作台使用 React、Rust API/Worker 与 Pi SDK；真实模型模式已接入 DeepSeek Flash 和 Mem0 个人记忆。当前状态和证据见 [CURRENT](CURRENT.md)，运行职责见[架构说明](architecture/README.md)。真实数据平台、正式认证和同事使用验收属于后续接入。

**语义权限的当前边界：**表负责人通过 `/source-syncs` 从 Datasight mock 目录的 `maintainer_id` 同步；按平台 `namespace + id` 匹配，不按同名表推断。字段继承所属表；本空间表维护人均可创建独立指标、文档等，首次保存者自动负责，超级维护者可调整归属。`DATA_AGENT_SEMANTIC_SUPER_MAINTAINERS` 是可信启动 JSON 配置，例如 `{"demo":["alice"]}`；未配置不授予超级角色。开发启动脚本显式配置 Alice，正式身份接入仍未实现。此角色只管理共享语义，不扩大平台查询权或个人资产范围。

**实施与验证边界：**[工程合同第17节](architecture/implementation-design.md#17-语义检索与上下文的实施合同2026-10-23)按[九阶段执行包](execution/semantic-runtime/README.md)推进，01–08及后续有界修复已有各自关闭证据；09按固定核心范围补验，工程修复不代替真实业务通过，当前状态只见CURRENT。运行与容量代码区分总窗口tokens、输入/输出tokens、请求体字节和单次请求超时：新模型修订校验容量，Pi原生摘要与普通请求使用当次实际输出cap，旧冻结profile沿用原限额。已核实DeepSeek型号的新配置初值为总窗口1,000,000、输入900,000、输出65,536、请求体8MiB和600秒；不能套到其他型号。实际证据和当前本地服务配置见CURRENT；不能将模型配置初值视为真实供应商600秒与8MiB极限验收已通过。

慢检索在会话锁外完成后，以最终短事务的一致性读时点核对知识/来源/资产；时点之前已提交的变化拒绝旧回执，时点之后的变化由下一次模型派发的上下文核验处理，不追踪每次语义修改并通知用户。Worker保留错误分类，暂态存储错误可恢复；明确模型失败和未知回执停止自动派发，未知占额保留，晚到回执沿原ID结算。单次临时终态写入失败已用短重试验证，持续断库叠加进程丢失没有被这组测试覆盖。

来源同步已接入后台队列：新命令 `POST /source-syncs` 返回202及 `sync_id/status/status_url`，页面通过 `GET /source-syncs/{sync_id}` 查看保存、整理、原文索引和知识索引各自进度。同步完成不代表后三项完成。来源整理、统一原文/知识索引、混合检索、活动任务和历史分析已完成所属增量验收；旧成功命令仍返回原200回执。v2工具续读与多任务答案组合已有完整工程证据，默认启用和存量切换在08专用环境演练，实际进度见CURRENT。

完整来源按JSON的UTF-8字节计量，单来源8MiB、单页16MiB；过大时批次明确失败并显示实际大小与上限，已保存的旧内容不被截断覆盖。后台同步没有100页完成门槛。`make verify-source-content verify-source-sync verify-source-upgrade verify-source-ui`分别覆盖完整存取与位置、分页及故障恢复、旧来源回填、进度界面；数据库验收串行运行，使用隔离合成库。极限样本的资源开销与临时环境调整见CURRENT，这些限制不等于每次模型输入量。

`GET /sources/{id}?version=<revision>&offset=<offset>&length=<length>` 返回 `SourceExcerpt`，位置单位为Unicode code point。三个参数须齐备，旧修订返回 `stale_source`，不会用旧位置截取新正文；无位置参数的全文入口保留旧快照兼容读取。文档URL的 `document-` 别名在入口转成 `SourceKey {kind:document,id}`，不写进文档真实ID。

来源批次成员、游标及待生效负责人已持久保存。`response_budget`由宿主分配，Rust裁剪并冻结回执，Pi无损接回；检索、支持内容、正文与个人资产各自续读。任务投影与`answer_parts`沿原Pi条目、工具和输出账本绑定：显式任务交接可定稿当前答案，普通单任务仍自然完成；后续工具或恢复不丢已定稿正文。健康会话导出检查点不再整读历史，外部恢复仍严格核验文件与确认leaf。上述修复的06/07整包证据见CURRENT；本地协议与存储验证不代表真实模型质量。

连续实施使用[九阶段执行包](execution/semantic-runtime/README.md)及[验收映射](execution/semantic-runtime/coverage-and-validation.md)。按当前增量推进；兼容统一版本先运行，再切新公共写入/索引，最后启用新消息v2。执行包不表示这些迁移或服务更新已经完成。

## 当前本地试用服务

现有内测工作台监听 `http://127.0.0.1:27173/`，API 与 Pi Bridge 分别监听 30780、30781。该实例沿用原试用库、合成身份、Mem0 和混合检索。模型为 Flash/high，工具合同为 v2，公共正文采用 `latest_only`，维护预填关闭。历史结果和报告可从工作台查看。原聊天与 embedding 试用授权已于 2026 年 11 月 18 日 17:27（北京时间）到期。重新发送付费请求需要新授权，重启沿用原账本。

这组端口属于既有本机实例。全新安装可按下文用 `make dev` 启动免费演示，默认端口为 5173。维护既有实例时，通过项目启动器 `scripts/development.py` 沿用同一模型和 embedding 配置、数据库、身份目录、平台状态和主密钥。先确认没有在途运行和查询，再停止原控制进程。启动后核对各服务健康、工作台登录、历史结果及账本。当前实例信息与本次实测见 [CURRENT](CURRENT.md)。

## 1. 固定的运行时与依赖

| 部分 | 固定版本与依据 |
| --- | --- |
| Node / npm | 26.8.1 / 11.19.0；`.node-version`、`package.json`，安装时检查 engines |
| React / React DOM | 19.3.0；通过静态渲染与 Vite 构建检查 |
| Vite | 8.3.2；依赖烟测生成临时 React 项目，输出在 `.local/` |
| Pi SDK | `@earendil-works/pi-coding-agent`、`pi-ai`、`pi-agent-core` 均由 npm 锁定为 1.4.0 |
| Playwright | 1.63.0；使用对应 Chromium，避免依赖会自行升级的日常 Chrome |
| Rust | 1.99.0，minimal 工具链加 rustfmt / Clippy；见 `rust-toolchain.toml` |
| Rust HTTP / 异步 / MySQL | Axum 0.8.9、Tokio 1.53.1、SQLx 0.9.0；依赖检查工具见 `tools/check-rust/` |
| Rust HTTP 客户端 / JSON | reqwest 0.13.5、serde 1.0.229、serde_json 1.0.151 |
| MySQL | 8.4.11 LTS，ARM64 镜像按 tag 与 digest 锁定 |
| Milvus | 3.0.2 standalone，配套 etcd 3.5.25 与 MinIO 官方组合，均使用 ARM64 镜像 |

Node 依赖由 `package-lock.json` 锁定，`make setup-node` 显式使用 `npm ci --engine-strict`；Rust 依赖由 `Cargo.lock` 锁定。升级时修改声明并重新生成对应锁文件，重跑相关检查；不能只改文档中的版本。

镜像来源、架构和摘要见 [infra/images.lock.json](../infra/images.lock.json)，实际执行配置是 [compose.yaml](../compose.yaml)。npm 安装脚本采用项目级允许列表：仅批准当前 esbuild 安装脚本；无需运行的安装脚本明确禁用，升级后重新核对。

Pi通过显式资源加载器与内存凭据/模型存储运行，不发现本机工具、扩展、Skill或私人配置。Pi运行本地模拟或显式选择的DeepSeek provider；两者分别记录证据。运行目录固定为合成目录，不把本机路径加进模型提示词。

Pi 的三个直接依赖统一使用 1.4.0。会话检查点保存 SDK 报告的版本；恢复 1.0.0、1.3.0 的旧会话时，保留已确认的 leaf、工具操作和预算身份。运行 `node tests/runtime/check-pi-sdk.mjs` 可离线验证。SDK 负责工具参数解析、会话历史和压缩，Rust 负责数据权限与查询授权。[版本迁移合同](architecture/implementation-design.md#178-迁移发布边界与恢复)

## 2. 安装和运行

以下命令均在项目根目录执行。首次需要网络下载安装包和镜像；检查只使用合成资料，不需要模型密钥。

### 本机工具

需要固定版本的 Node / npm、Python 3.10+、Make、Rust，以及 Colima、Docker CLI 和 Docker Compose。已核对的本机版本是 Colima 0.10.1、Docker CLI 29.3.1、独立 `docker-compose` 5.3.1。独立 Compose 命令可用时，不要求额外安装 `docker compose` 插件。

若当前终端找到旧版 Node，先调整当前终端的 PATH 或使用支持 `.node-version` 的版本管理器。Apple Silicon Homebrew 的 Node 通常位于 `/opt/homebrew/bin`。检查脚本会拒绝错误的 Node 版本，不能把另一个版本的通过当作固定版本的证据。

Rust 通过[官方 rustup](https://rustup.rs/)安装；本机准备采用 `--no-modify-path`，没有改写 shell 启动文件。Make 默认使用 `$(HOME)/.cargo/bin/cargo`；其他安装位置可设置 `CARGO=cargo`。

```sh
node --version
npm --version
make setup-node setup-rust
make infra-up
```

`setup-node` 使用 `npm ci` 并安装锁定的 Chromium；`setup-rust` 按锁文件获取 crate，rustup 读取工具链文件准备相应组件。Colima 使用项目专用 `data-agent` profile，4 CPU、6 GiB 内存、30 GiB 数据磁盘容量上限；磁盘是虚拟盘容量，并非立即占满。只读共享 `infra/` 和 `.local/infra/`，不共享整个用户目录。

启动命令不切换全局 Docker context；后续操作始终指向 `colima-data-agent`。数据使用专用命名卷，服务只对本机回环地址开放。这里的本地环境不是对外部署或正式身份验证方案。

| 连接 | 地址 |
| --- | --- |
| MySQL，库/应用用户均为 `data_agent` | `127.0.0.1:13306` |
| Milvus REST / gRPC | `127.0.0.1:19531` |
| Milvus 健康检查 | `http://127.0.0.1:19091/healthz` |

MySQL 容器限制1GB，表缓存400/400、临时表内存64MB；配置由Compose实际应用，不能仅用临时SET后声称重启仍生效。etcd 和 MinIO 仅在专用容器网络中访问。端口冲突时启动失败并报告，不接管其他项目已占用的端口。

### 检查

```sh
make verify
make verify-browser
make verify-infra
```

| 命令 | 验证范围 |
| --- | --- |
| `make verify` | 准备材料、合成 SQLite 参考、React/Vite/Pi 基础导入、Rust 格式与 Clippy、临时本地 HTTP JSON 往返 |
| `make verify-browser` | 在随机本地端口启动原型，用锁定 Chromium 运行既有 151 项断言；检查后关闭服务和隔离浏览器 |
| `make verify-infra` | 真实本地 MySQL / Milvus 检查，以及 Rust SQLx 的参数绑定与临时表读写；需要专用容器已启动 |
| `make infra-status` | 查看专用栈的当前状态 |
| `make prototype` | 在本机 8765 端口展示既有原型；端口已占用时沿用已有原型服务或先处理占用 |

Node 构建及浏览器环境证据写入 `.local/checks/`；归档原型的浏览器报告和截图写入 `.local/checks/prototype/`。dev_co 检查证据写入 `.project-workflow/`。本地生成日志不默认纳入 Git。

### 停止

```sh
make infra-down
make vm-stop
```

前者关闭专用服务并保留数据卷；后者停止该项目虚拟机，释放内存。再次 `make infra-up` 恢复环境。不提供自动删除数据卷的快捷命令；需要清空时先确认目标和数据范围。

## 3. 本地配置与凭据

直接启动 API 或 Worker 时，用 `DATA_AGENT_DEFAULT_SPACE_ID` 指定登录与轮询空间。本地启动器和隔离测试会提供合成空间。执行查询从记录所属会话取得空间，预填和索引从已领取的任务或对象取得空间。 已初始化的数据库继续使用原空间 ID；修改此配置不会迁移已有数据。

`DATA_AGENT_HTTP_UPSTREAMS` 接受逗号分隔的主机名、IP 或 CIDR。未设置时只允许回环地址。容器部署可以显式填写上游服务名，例如 `platform,agent,mem0,milvus`，也可填写使用字面 IP 的私有子网。HTTP 客户端按配置的源直接请求。生产模型和嵌入仍沿各自的 HTTPS 及业务配置校验。

API、Pi Bridge 和 Mem0 默认监听 `127.0.0.1`，需要在隔离网络内互通时可设置 `DATA_AGENT_BIND_HOST=0.0.0.0`，再配置对应的上游地址。API 在报告健康前应用数据库迁移。独立启动的 Worker 最多等待 30 秒，核对同库已完成当前迁移后才领取作业。平台暂不可达且无法核验恢复来源时，原作业保留等待。Bridge 无法建立连接时退回未派发的尝试。Pi Bridge 停机时关闭监听和空闲连接，完成已接纳请求后关闭对应池连接。

Mem0 最多同时执行 32 个业务请求，额外 16 个连接用于接收请求和返回繁忙响应。读取槽满时在监听队列等待。符合正文限制的 POST 收完请求体后，业务槽已满时返回 `503 memory_busy`。提取的候选向量等待正式发布，同租户其他资产可在提取期间继续索引。

分词加载依次使用显式 `DATA_AGENT_RESOURCES_DIR`、可执行文件旁的 `resources/` 或开发资源目录。前两种目录下均须有 `deepseek/`。词表按所选模型校验固定 SHA-256，读取成功后缓存。补齐缺失文件后可重新加载。

环境脚本只为新建的项目环境生成本地开发密码，保存在忽略目录 `.local/infra/`，文件权限为 0600。已有文件不覆盖；它们通过只读 secret 文件交给相应服务。不能将该目录上传 GitHub。

模型配置模板仍在 `.env.example`，当前检查不读取用户的 `.env`、旧密钥或本机 Pi 凭据。真正调用模型前，需要明确实际端点、模型标识、材料范围和调用预算。依赖已安装不等于可以无限调用模型。

## 4. 正式工作台与增量检查

`make dev` 构建Rust和React，并启动API（8780）、Pi Bridge（8781）、Worker及Vite（5173）。全部仅监听回环地址；端口已占用时失败，不关闭其他进程。用`.local/development-cockpit/identities.json`中的alice或bob值登录，文件由启动器生成并设为0600。已有身份文件保留；Ctrl+C仅关闭当前应用进程，MySQL会话数据保留。`make verify-startup`验证同一启动器后自行停止。

默认来源为`docs/sources/cockpit`，日常运行目录为`.local/development-cockpit`。mock启动器按运行目录建立稳定的独立MySQL库，并写出不含凭据的`environment.json`；API、Worker和平台共同加载这份资料。换运行目录会得到另一隔离环境，重启同一目录保留会话。旧零售只用于已有回归测试，测试显式选择旧来源，不与新日常库混用。

本地身份文件可添加开发账号（例如 `carol`），使用独立生成的64字符随机凭据；重启启动器后生效。`internal` 仅供服务间调用，不注册为登录账号。新增身份本身不授予语义维护权：在本地 Datasight mock 的 `catalog.json` 中指定样例表的 `maintainer_id`，由超级维护者调用 `/source-syncs` 同步后，表负责人才能编辑相应语义。这样可同时保留超级维护者、表语义维护者和普通用户进行试用。

| 命令 | 当前验证行为 |
| --- | --- |
| `make verify-runtime-capacity` | 容量公式、实际provider与摘要输入、模型配置UI、新配置原生压缩、SDK工具事件与输出队列边界；本地协议替身不代表真实模型质量 |
| `make verify-retrieval-lease` | 真实MySQL慢读取续租、会话行锁探针和并发停用拒绝 |
| `make verify-worker-storage-recovery` | 临时存储失败、原scope恢复、错误码落库、未知模型回执晚到结算和长运行续租 |
| `make verify-upgrade-current` | 真实MySQL current/旧档精确回退、来源分批/并发回填、latest-only与archive兼容，启动配置及资源清理 |
| `make verify-upgrade-frozen` | 整理/预填必要输入冻结与实际终态释放，未知调用保预留、晚到usage原身份结算 |
| `make verify-upgrade-index` | 公共A→B切换、raw补登/移交/索引恢复、尾部/范围及个人目标不变；旧archive并发回归 |
| `make verify-compatible-restore` | 旧合同/profile/authority与原Pi会话、混合用途摘要、丢查询回执后重启查证、到期历史不重跑、个人版本及跨v1/v2答案保留 |
| `make verify-code` | Rust fmt/Clippy、TypeScript类型检查、正式React构建 |
| `make verify-contracts` | 同源产物一致、Rust/JS正反例与序列化往返 |
| `make verify-runtime-flow` | 真实页面提交、Pi受控工具、持久结果、身份隔离、刷新、双Worker串行和失败终态 |
| `make verify-recovery` | 三个进程退出点和原操作恢复；Worker 停机等在途工作完成与过期会话清理 |
| `make verify-architecture` | 导入/SQL归属及故意反例、真实MySQL当前读取/事务快照/锁序/并发 |

测试只创建和删除自己随机命名的临时数据库，使用本项目新生成的开发密码；日志与截图在忽略的`.local/checks/`。本地模拟provider调用也向Rust预留/结算调用预算；正常新输入不设累计调用次数、默认累计费用或总时长硬上限，恢复仍沿原scope。显式有限夹具和旧数字scope保持，连续临时失败3次、取消与单请求超时继续生效。生产认证与真实 Datasight 仍需接入验证；真实模型验收遵守单独的持久试验额度。

### 兼容升级与公共索引切换

统一交付以同一源码指纹、`Cargo.lock`和`package-lock.json`为版本依据；包内的`0.1.0`或`0.0.0`不能单独识别本次升级。08开工HEAD为`04d27d06ba7b97d4cf3e288d4cf9e6300ef491a9`，另有保留的未提交改动，实际构建输入以CURRENT引用的当轮审查和验收收据为准。

| 交付部分 | 版本与构建入口 |
| --- | --- |
| Rust API / Worker | 两个crate均`0.1.0`；分别运行`cargo build --offline --locked -p data-agent-api`和`cargo build --offline --locked -p data-agent-worker` |
| Pi Bridge / Web | 根包`0.0.0`；Node 26.8.1、npm 11.19.0；Pi三个直接依赖精确锁定1.4.0，`npm run check:types`与`npm run build:web`验证当轮源码 |
| MySQL | 8.4.11；API沿原数据库执行嵌入迁移。`202610300003_public_content_revisions.sql`和`202610300004_source_revisions.sql`新增必要修订元信息，不删旧全文档案 |
| 公共索引 | Milvus 3.0.2；集合身份由当前配置记录，公共目标变更不改个人Mem0目标 |

统一启动器记录非秘密配置于 `environment.json`。默认采用 `archive` 和原数据库摘要对应的公共集合。新运行使用现行工具合同，旧操作用原登记身份精确接回。向量、模型与个人 Mem0 各自使用自己的配置。

| 选项 | 作用 |
| --- | --- |
| `--public-content-retention archive\|latest_only` | 只改变新公共修订的全文保留策略；旧档、任务、SQL、输出、调用账本和个人资产版本保留 |
| `--public-collection <name>` | 选择公共Milvus集合；不自动搬数据、不删除旧集合，切换后需由维护入口登记重建 |
| `--prefill disabled\|proposal` | 关闭语义预填，或把模型复核后的表和字段说明写入负责人待审队列。提案模式需要单独配置维护模型及有效额度 |

演练始终使用独立`.local`运行目录和合成库，按以下顺序执行。每一步保留原运行目录及数据库，停止该实例后重新启动统一版本；不能用新运行目录的空库冒充原状态升级。

1. 先用当前版本、`archive` 和原公共集合启动。迁移与current回填从原身份继续；核对来源、知识、人工值及必要依赖。当前修订读current，旧修订只精确回旧archive；缺失旧全文明确不可读。
2. 核对实际读取、历史、authority和恢复入口，再显式选择`--public-content-retention latest_only`。新修订同事务保存current、版本元信息和待办；进行中整理/预填保留必要冻结材料，实际终态释放临时正文，unknown仍占原预算。已保存复核成果但尚未应用的整理若遇来源停用/删除，恢复时与原作业同事务收尾并释放材料；启用来源仍沿原成果应用，不重新调用模型。
3. 停止原公共writer后，以`--public-collection <新集合>`启动同一实例。使用维护者页面“重建检索索引”或`POST /knowledge-index/rebuilds`登记当前知识与raw；重复同一`operation_id`接回原回执。旧raw作业的有效租约内不旁路，租约到期后由普通索引消费流程分批接续，保原作业身份、已用次数及冻结Embedding回执，无需另发维护操作。等待当前目标完成，核对中文、范围过滤及长文尾部。切换间隙允许明确降级和精确回读，旧集合保留且停写。
4. 从原会话恢复，验证原 Pi 检查点、已完成回执以及原调用身份。新工具登记采用现行合同。
5. 回退时先停新写。兼容版本可指向旧集合读取，并由当前owner核权限、修订和正文；也可恢复升级前的一致备份。新结构已有写入后，不能直接启动不认识它的旧writer。

旧已登记的任务更新先按原wire指纹接回ledger；同v2中合法旧shape且registered无receipt的create/revise由宿主识别内部方言，按旧决定格式完成。新v2登记仍用CurrentAnalysisUpdate，模型不能选择兼容方言，迁移后的新状态不降版。草稿保存只要求LockedRun本条消息已归属及任务/条件/来源有效，其他旧失败输入仍由执行确认门检查；准备草稿不增加执行权。相关接缝为`check-tool-contract-version.mjs --filter=registered_legacy_decisions_`、`check-workflow-reliability.mjs`和`check-prefill-materials.mjs --field-evidence`，它们与真实效果分别报告。

08的可复现入口及当轮结果保存在CURRENT。09验收实例显式采用`--public-content-retention latest_only`；本地模拟层另选`--memory builtin --retrieval lexical`，真实层按有效授权选独立profile、库、公共集合与Mem0目标。启动后核首条run的合同和冻结profile，不能只核命令行。大窗口聊天配置通过管理员模型定义保存；启动器的旧部署profile仍受legacy合同限制，不能直接把900000输入塞入该格式，维护模型与聊天配置分开核对。局部升级会话、公共切换或本地协议通过，均不等于完成真实模型验收、发布或更新日常服务。没有获准端点和额度时，不执行上面的真实模型/向量配置；无费用检查使用测试脚本自建的回环协议端点。

### 完整业务验证

- `make verify-query-workflow`：SQL只读检查、条件/草稿版本、确认、结果与取消查证。
- `make verify-knowledge-workflow`：人工保护、来源版本、长文与链接、个人资产隔离、失效上下文、任务撤回和取消。
- `make verify-mvp-browser`：正式页面、历史、草稿、SQL/结果/图表/CSV，桌面和手机。
- `make verify-mvp-regression`：代码、原协议/恢复/锁边界、Pi会话与原生压缩、完整工具协议。

工作台历史权限可用 `node tests/mvp/check-grounded-answers.mjs --history-browser` 核对两页已加载答案、SSE 重放和平台故障后的读取。用 `node tests/mvp/check-task-query-answers.mjs --history-permissions` 核对冻结的组合答案只隐藏撤权部分，并验证明细过期时的历史正文。获取结果及 CSV 的逐用户撤权用 `node tests/mvp/check-table-catalog-access.mjs`。这些检查沿用隔离 MySQL、合成平台和本地模型协议。

MySQL集成测试串行运行。查询跟踪、索引和语义预填在同一Worker中的独立异步任务运行；同一Pi会话仍串行。检索融合精确名称、关键词与Milvus候选，所有命中回源核对权限、当前版本、状态与来源。向量不可用时返回明确降级；候选限额和索引积压均标明覆盖不足。常用表可优先分析表及字段，普通表首次只做基础导入并可检索，深入分析按需发起；来源改版仍自动重分析全部受影响对象。配置版本独立于知识版本。预填固定分析和依据复核各一次，只有两轮引用/格式和当前版本全部通过才应用，人工值保留。回环协议与真实模型质量分别验收。

### 在同一对话中等待多项查询

说“执行这条”后，查询显示为紧凑的运行组件；可以继续发消息、查看资料或再发起另一条SQL。每项查询有独立停止入口，已执行的SQL和参数保持原值。完成、失败或停止会在对话追加通知，点击“查看结果”或“查看查询”回到对应组件；输入草稿不受影响。

结果表格和图表最多预览前10行。“下载CSV”读取该查询已保存的各页；当前合成平台最多保存1000行，超出时页面明确说明截断。预览限制不修改SQL，下载不重新执行查询，也不扩大读取权限或结果有效期。

已加载消息中的查询不会因完成而移动。若确认事件还在未加载的历史页，查询暂置顶部，加载该页后恢复原位置。补更早消息时保持阅读位置；正在阅读历史时，新结果不把页面拉到底部。短高度窗口允许页面滚动，发送按钮始终可达。

临时无法读取对话时，页面保留现有消息并自动重试；读取恢复后清除这项提示。发送等操作的失败仍独立显示，未发送的草稿保留。已选方法较多时仅该区域滚动，不占满消息区。

针对性检查：`node tests/mvp/check-background-queries-browser.mjs` 用Pi SDK、合成模型和可执行合成SQLite验证长查询中续聊、三项查询同时运行、反序完成、独立取消、重启恢复和短视口。测试只推进隔离平台的完成时钟，真实执行SQL并核对既有独立参考值；不代表真实模型语言准确率。`check-background-query-state.mjs`另验四项长查询均能被领取，以及未提交/排队查询取消时的唯一终态通知。`check-query-boundaries.mjs`另验10行预览、25/5/0/1000行CSV、精确数值、横向滚动、历史补页、截断和失败。结果与本轮完整验收见CURRENT。

`make setup-rust`仅获取锁定的Rust依赖。共享向量使用 `infra/embedding-model.json` 固定的百炼 `qwen3.7-text-embedding`、1024维，运行时不下载本地权重。文本分成360字符窗口、280字符步长，每对象最多128片段，超限明确报告；不加旧模型前缀。请求最多20条，以每条UTF-8字节数加64 tokens模板余量估算，总预估不超过8192（正文也不超过8192字节），20秒超时、无网络重试。Milvus本地端口19531，凭据只通过忽略文件提供。

Mem0的向量接入也按每条UTF-8字节数加64 tokens预留模板开销，最多20条，总预留不超过8192。两条向量路径均按provider实际usage结算；估算不构成服务端token硬限制，实际超预留仍封锁账本。不得因短文本或SDK批量失败绕过预算检查、隐式重试或重置历史。

共享向量配置可直接复用 `.local/memory/configuration.json` 的 `embedding_url` 与 `embedding_key_file`，也可使用 `infra/embedding.example.json` 格式单独配置。密钥文件权限0600。共享集合名为 `data_agent_shared_qwen1024_<数据库摘要>`，与Mem0个人集合分开。把 `infra/embedding-profile.example.json` 复制到 `.local/embedding/profile.json` 后按已授权范围设置有限额度。profile不是密钥，也不自动创建新的授权。

```sh
python3 scripts/development.py --model deepseek \
  --model-profile .local/model-workflow/configuration.json \
  --embedding-configuration .local/memory/configuration.json \
  --embedding-profile .local/embedding/profile.json
```

`ModelProfile`冻结聊天模型配置并关联同一请求内的共享/个人向量调用预算；独立 `EmbeddingProfile`（trial_id、call_limit、cost_limit_micros）管理共享索引与页面搜索，沿用持久账本和一小时试用期限。重启不重置额度。默认 `make dev` 使用词法检索，不读取部署 `.env` 或调用百炼；未建立空间模型配置时聊天使用模拟模型，已有真实模型配置继续生效；`--retrieval lexical`可在真实模型模式显式使用词法通道。

**从旧共享索引迁移：**保留原MySQL，以新启动配置运行；Worker按当前知识版本自动重建1024维集合。旧384维集合不会混用或自动删除，个人索引也不改变。成功向量与usage原子保存在MySQL，相同版本重建复用回执；回执未知不自动重发，集合变化也不为旧作业更换预算。新维护配置只供尚未绑定预算的新对象版本使用。现有目标维度错误时明确拒绝，页面与工具显示向量不可用并保留词法检索。

`make verify-shared-embedding`验证协议、租约、预算和失败恢复；`make verify-hybrid-retrieval`验证1204张合成表的应用索引与回源（协议向量，不是质量评测）。`node tests/mvp/run-shared-embedding-trial.mjs --run`需要已授权的百炼调用；`--audit`只核对既有真实证据，不付费。四个原中文检索题的真实小样另列结果，不把它称为千表准确率。

真实DeepSeek启动默认启用组合检索；可显式运行`python3 scripts/development.py --retrieval lexical`。更换collection或模型后，旧索引完成状态失效。维护者页面“重建检索索引”及`POST /knowledge-index/rebuilds`使用operation_id幂等排队，从当前MySQL重建索引；正式知识版本不变。回执未知先查已存在的不可变片段，每个作业最多3次；第3次领取后进程中断会明确失败，仍可经该入口重建。

`make verify-hybrid-retrieval`在独立数据库和临时Milvus collection中导入1204张合成表，验证中文检索、精确名称、实际写入回执丢失、旧版过滤、个人资产隔离、服务降级，以及保留MySQL后的索引重建。实际结果统一见CURRENT，测试规模本身不构成通过证据。

目录分页必须保持namespace、snapshot_id及authoritative一致；仅完整权威目录允许停用缺席对象。采集起点固定来源头与范围代次，完成即使内容未变也推进范围代次，晚到旧快照不能执行删除。新后台批次只认现有作业租约：每页网络读取在事务外，保存内容、成员、待办及游标同事务；中断沿原批次和已提交游标重领。终态失败保留前页内容，不切换整批负责人，不退休缺席对象；原命令重传仍回该失败批次。旧前台fetching记录继续保留原15分钟中断判断。语义维护的分析/复核路径仍沿原维护许可；聊天单请求超时按冻结模型配置，Worker持续续租，正常任务无按累计调用数推导的整轮期限。

预填先按同版实际表/列定位核心原句及DDL，剩余额度再分配普通材料前缀；sources、supporting_excerpts、最终metadata和coverage共同冻结。发送、复核和引文白名单消费同一可见集合，未交付的metadata原句同步撤下；body与独立片段维持24576 UTF-8字节预算，metadata的重复字节计入完整请求容量。复核保留首阶段核心片段及原引文，再补固定后续窗口；终态释放临时metadata/原文，保留结果、范围、失败和费用。

预填把同源`PrefillResult`作为原生`submit_semantic_prefill`工具的参数Schema，只列待分析的语义条目。思考模式使用auto工具选择，off指定唯一提交工具；服务只接受一次完整同名工具参数，按当前来源继续验证后才保存建议。工具只提交建议，不执行业务副作用。服务端要求完整覆盖，拒绝空结果、漏条目和来源事实条目。没有业务资料时可以留空说明，但必须记录明确缺口及已查材料引用。`verify-knowledge-workflow`同时运行这些纯Rust反例与实际Worker拒绝/人工保护流程。

维护请求在`prepare_submission`内先组装system、实际user材料（含草稿、supports和quote_catalog）及展开后的同源工具Schema，再核请求体字节门与输入容量。输入计量由原owner内的`input_tokens`适配完成：按固定公开Flash-1017/Pro-0813编码格式组装完整prompt，function使用Python默认JSON分隔空格，再一次执行官方tokenizer的BPE；HTTP外层转义不重复计入，也不把独立分词片段简单相加。这样既拒绝字节门内的高密度输入，也保留原中文长材料的正常容量。公开编码token数超过`profile.input_limit`返回现有`payload_limit`，发生在维护预留/HTTP之前；实际`max_tokens`与预留仍取同份profile.output_limit，结算继续核真实usage。固定数据、MIT许可、指纹和隔离的Python独立参考环境见[编码资产说明](../crates/data-agent/resources/deepseek/README.md)。应用只使用Rust本地计数，未增加远程计数服务或新模型调用。

启动器的 `--prefill proposal` 将经模型复核的预填写入负责人待审队列，正式条目和人工覆盖在负责人采纳前保持原版本。传 `--prefill disabled` 关闭维护模型调用。聊天、检索、个人记忆及各自模型配置仍沿原入口。

上述推导只覆盖已核对的公开编码器形状（两条纯文本消息、一个无namespace函数，无历史/图像/response_format），不是服务端输入硬限制。官方托管API未给出与公开编码器逐字相同的模板保证，off的强制工具选择也未在公开encoder中展开；本地检查不能据此声称所有托管别名/模板都有无条件硬上界。真实维护通道是否具备发送条件以CURRENT的具体证据为准，不能从配置了input_limit或固定模拟usage推断。公开依据：[Flash编码器](https://huggingface.co/deepseek-ai/DeepSeek-V4.1-Flash-1017/blob/main/encoding/encoding.py)、[Pro编码器](https://huggingface.co/deepseek-ai/DeepSeek-V4-Pro-0813/blob/main/encoding/encoding_dsv4.py)、[官方用量说明](https://api-docs.deepseek.com/quick_start/token_usage/)；本轮保存的版本指纹与复核结果见CURRENT。

工作台解释与预填都区分程序约束、业务文档约定、样例未覆盖和未知。描述某个值可能存在时，模型需核对完整加工及目标表全部约束；描述某组合不能保存时，需有实际排除该组合的谓词，并检查合法反例。预填第二次调用着重挑战草稿的推断及前后矛盾。这些是模型分析要求，程序对引用与结构的校验仍不能证明业务推断正确；真实模型验收须另做独立语义复核。

官方参数允许较大的completion上限；项目数据profile保留1024/2048/4096/8192/16384/32768几个有限档，预留与结算使用同一档，截断一律拒绝。32768用于实际复核在16384截断后的有限扩容，思考与正文共用completion额度。历史I0任务小样仍限定1024。具体质量与延迟由真实样本验证，不由输出容量保证。

数据profile的请求体上限可配置至128KiB。真实中文调查中，Pi原生压缩须保留最近一组工具回执，这组原文、系统工具定义和摘要合计可能超过旧64KiB；128KiB给这组原文留出空间，之后仍由Pi原生压缩历史。旧64KiB配置继续执行自己的上限，超128KiB仍在预留与发送前拒绝。字节门槛不等于token硬上限，每次返回usage仍按原profile核验；历史I0的2048字节与4096输入约定保持。

范围、最新结果和仍未完成的证据统一记录在 [CURRENT.md](CURRENT.md)，不在本文件另建任务状态表。

### 定向试用与问题复核

当前使用[座舱语音100项试用包](dogfood/cockpit/README.md)，按准备说明检查资料与服务，真实模型试用另按用户授权执行。`make verify-cockpit`只检查数据、语义、用例和固定mock接入，不代跑100项真实试用。

重放历史120项手册时，API、Worker与平台统一指定`DATA_AGENT_SYNTHETIC_SOURCE_DIRECTORY=docs/sources/analysis`。该资料是历史连续月份零售夹具，与当前座舱语音默认资料分开；不能混用另一运行目录的参考数字。角色在实际环境重新核对，凭据只取相应运行目录的`identities.json`，不要放进报告或模型提示。

优先按[试用交叉审计](reviews/dogfood-20261019.md)复测限定域查空/明确扩大、歧义先澄清/已采用口径直接继续、整数分/元两位，以及含粘贴SQL的修改后执行。模型行为查看实际工具参数、回执与持久回复，不能只看回复是否声称遵守范围。执行被明确拒绝后可在原请求仍有效时修正工具参数；unknown则沿原身份查证，保留预留，不能换ID重做。

`node tests/mvp/check-background-queries-browser.mjs`覆盖后台查询、API重启、同步失败恢复和发送失败，保留输入框位置差小于3px、草稿、焦点、历史位置及单查询幂等。临时反馈位于对话滚动区，不随提示出现或消失改变输入框位置。

`check-hybrid-retrieval.mjs`先建1204表索引，再两次重建；内部每阶段有900秒等待，整条命令另有导入、故障和清理。试用驱动在总共900秒强杀，不足以判断某阶段卡死。保留原规模与阶段上限，记录开始、阶段进度、完整退出及清理结果；超时或只完成一段都不能计整项通过。真实模型试用继续遵守本次已授权模型和费用范围，不因补测重置数据库、trial或旧unknown操作。

## 5. 每个增量怎样防止偏离要求

1. 先读 CURRENT 的 `delivery.increment`，对照系统设计第21节的需求编号与模块契约。状态为 `planned` 表示尚未实现；本轮需求是该增量要覆盖的部分，不意味着整个MVP已完成。
2. 开始实际编码时将状态改为 `active`。按已有验收预期实现对应测试，在 `acceptance.command` 绑定真实 argv；把相应代码、契约、测试、锁文件列入 `verification_inputs`。命令为空就保留未验证，不以材料检查替代。
3. 独立审查者核对原要求、代码、测试预期、范围变化和已有运行结果。`review.record` 引用 JSON 记录，字段为 `reviewer`、`conclusion: "passed"`、`scope_sha256`、`summary`；摘要来自检查器 `review_scope(root, delivery)`，绑定所审契约、输入、已确认决定和检查器，排除审查文件自身避免循环。重新改代码、测试或要求后须重新审查；仅重跑测试不能沿用旧审查。重要验收改动按 AGENTS 的规则在 CURRENT 说明原因和依据。
4. `make verify-delivery` 核对36项要求没有遗漏、当前增量可追溯，并运行检查器自身的反例测试。该命令通过只说明记录和检查机制有效。
5. `make verify-increment` 才进行增量关闭检查：先核对真实输入、命令与审查记录，再实际运行绑定的验收；命令失败、超时或运行中输入变化均拒绝。外部调用仍受原授权与费用上限约束，不因为填写命令就获得授权。
6. 通过后将返回的 `.local/delivery/` 证据路径写入 CURRENT 的 `delivery.increment.evidence`，才可把本增量置 `complete`；再次运行普通检查会核对证据与当前输入是否一致。证据不代表尚未覆盖的要求、真实模型或平台已经通过。

`allowed_paths` 供分工和审查使用，不是系统写入权限。当前脚本与记录由同一工作区持有者可编辑，不能防止恶意篡改，也不能自动证明一段测试的断言足够；预期是否符合用户原意由需求对照和独立审查负责。没有安装会话Hook或CI保护，不能称为已经自动拦截所有coding agent。

## 通过管理页接入聊天模型

超级维护者登录后，主导航显示“模型配置”；角色仍来自`DATA_AGENT_SEMANTIC_SUPER_MAINTAINERS`的当前空间可信名单。普通用户只看到工作台里的可选模型。

1. 添加服务：选择供应商类别、Pi原生协议，填写API基础地址和API Key。兼容服务可以使用非内置Model ID，无需修改源码。Chat Completions与Responses的基础地址通常以`/v1`结尾；Anthropic填写服务根地址，SDK会添加`/v1/messages`。
2. 添加模型：选择所属服务，填写实际Model ID、展示名、是否支持思考、开放的思考档位、上下文/输出/请求体上限、价格。支持思考的模型即使只开放off，也要勾选思考能力，以便SDK显式关闭。Anthropic按模型文档选择预算或自适应方式；预算模式最高high且思考时输出至少2048，xhigh/max必须支持adaptive。Responses输出至少16。页面价格单位是美元/百万tokens；按未命中缓存输入价填写。服务实际能力仍以供应商为准，不因填写更大上限获得额外能力。
3. 启用模型并“设为默认”。新对话使用此默认值；已有对话保留自己的选择。保存配置不会调用供应商或产生模型费用，随后发送消息会使用配置的服务。

新增模型的总上下文留空，须按具体型号已核实能力填写。当前仅 `deepseek-flash` 提供显式1M窗口预填；供应商相同不代表所有型号窗口相同。旧消息继续使用原冻结配置。容量组合须同时容纳输入、输出、Pi两段摘要和近期保留，保存时与运行时分别核验。

仅接受公网HTTPS地址，禁止URL内凭据、查询参数和内网地址；重定向关闭。测试模式的回环HTTP例外只用于本地合成协议夹具。密钥保存后不回填，编辑留空保留；变更地址、供应商或协议须重新输入密钥。启停可恢复，没有删除历史修订入口。

API首次加密配置时在`DATA_AGENT_MODEL_KEY_FILE`创建32字节主密钥，默认`.local/model-configuration.key`，Unix权限0600。该文件不进Git；备份/迁移数据库时也须安全备份/迁移同一密钥，多API实例须使用同一文件内容。已有密文而文件缺失、权限不当或解密失败会报错，不会生成替代密钥掩盖丢失。不应手工覆盖；当前不提供在线主密钥轮换。

启动DeepSeek profile在空间首次初始化时提供兼容Flash/Pro目录，并将当时API进程收到的密钥加密封存为服务版本1；若未提供则显示缺少密钥，需要管理员补录。之后编辑页面不会重写环境文件，重启也不会覆盖持久配置。原消息保留原连接修订与模型费率，停用则阻止后续模型请求；密钥轮换/地址编辑本身只作用于新消息，需要立即阻止旧请求时先停用服务。升级前已经接收且没有配置版本引用的历史消息仍使用原DeepSeek环境适配，不能追溯恢复当时未保存的密钥；停用原部署服务可阻止这些旧消息发送，不受当前逻辑模型改绑影响。新消息全部使用版本引用。正常新消息不设累计调用、默认累计费用或总时长硬上限，连续临时失败3次及单请求超时保持；旧有限scope与显式试用费用帽不重配。Mem0和向量服务仍用下方部署配置。

每个空间/服务修订有独立Pi运行身份，切换账户或服务时保留公开历史和工具回执，但不发送旧连接的推理签名。关闭SDK隐式模型回退与额外工具注入，实际输出上限在领取发送许可前再核对，SDK不能扩大管理员设定的上限。

OpenAI 服务在明确选择供应商时默认使用 Responses，地址例子为 `https://api.openai.com/v1`；例子不自动填入地址，也不覆盖已输入的地址，协议仍可编辑。密钥由管理员在原页面输入，保存后只显示配置状态。不要把会话里贴过的 Key 复制进源码、命令或验收日志。

2026-11-06 核对的可选配置为 `gpt-6.1-sol`、展示名 `OpenAI GPT-6.1 Sol`、Responses，支持思考并开放 `low/medium/high/xhigh/max`，本轮代表验证使用 `high`。总窗口为 1,050,000 tokens，最大输入 900,000、最大输出 128,000（包含推理输出）、请求体 8 MiB、provider 请求超时 600 秒，能力来源选 `admin_declared`。依据为[官方型号页](https://developers.openai.com/api/docs/models/gpt-6.1-sol)和[部署说明](https://developers.openai.com/api/docs/guides/deployment-checklist)；账户实际可用性仍须由该账户请求验证。新增为可选模型即可，空间默认值按管理员选择，代表对话显式选择模型和 high 后发送新用户消息，以该消息的冻结 profile 为准。旧消息恢复继续使用原修订。

该配置沿现有容量公式得到 trigger=879000、historyReserve=171000、toolReserve=21000、keepRecent=65536；Pi 1.4.0 的模型目录标注 272,000 tokens，运行时采用管理员声明并冻结的 `context_window`。有效 high 位于原生 `input` 的末次 `configuration_update.reasoning.effort`，顶层 `reasoning.effort=medium` 沿 SDK 兼容策略保留。Responses 使用 `store:false`，同一服务修订的 encrypted reasoning、工具 call_id/result 及消息 phase 由 Pi 原生续接，不另拼消息历史或启用服务端自动压缩。

本组 Standard 请求的两项折算费率可暂填输入 5、输出 15 美元/百万 tokens，分别保存为5000000、15000000微美元/百万 tokens。这是覆盖长输入、将缓存按输入上界折算的保守估算；官方缓存和长输入分档未由两字段完整表达，供应商账单另行对账。用量沿实际 usage：输入包含缓存，输出已包含推理消耗，不重复相加；金额按 `ceil((input_tokens × input_rate + output_tokens × output_rate) / 1000000)` 计为微美元。[官方价格](https://developers.openai.com/api/docs/pricing)。

派发失败在现有 bridge 本地日志中记录 `event=model_dispatch_failed`。`stage` 区分 `payload/reserve/send/provider/finalize`，并携原 `run_id/call_attempt_id`、固定 `path`、`elapsed_ms`、`http_status`、客户端已确认的 `reserved/sent` 和有限 `reason`。诊断不输出任意异常原文、地址参数、请求头、提示词或工具正文。reserve 超时只说明未收到回执，不能据此断言宿主未处理；send 状态未知保留原操作和预留，结算回执丢失只重送原结算。宿主普通HTTP请求的10秒与冻结的provider 600秒分属不同阶段，日志分类不改变原对外错误码或重试规则。宿主错误元信息通过私有符号随原Error传递，保持SyntaxError、TimeoutError等原类型，不复制请求体；Bridge沿原`bridge_failed`日志记录finish/host_request/delivery阶段、固定路径、HTTP状态、耗时、有限异常类型和原因，原HTTP响应仍只返回原code。旧诊断开关下的任意error.message输出已移除。成功provider后的答案finish失败与模型finalize结算失败分别定位；本地注入TimeoutError只证明分类接线，不证明某次历史失败的底层原因。

本地无费用验证：`node tests/runtime/check-configured-provider.mjs`和`node tests/mvp/check-model-configuration.mjs`。前者核实际HTTP适配/Pi诊断及所选型号原生请求、容量；后者需要已构建服务与隔离MySQL，包含真实Pi协议工具回合、跨空间边界和浏览器操作。它们只调用合成供应商，不能代替真实账户和模型质量验收；当前真实状态见CURRENT。

## 6. 真实模型小样与取消

I0-02仅验证受控任务工具和模型协议，不生成或执行数据平台SQL。工作台的模型标签取自服务端；“停止生成”只停止指定run，保留已保存任务，不代替后续任务/查询取消操作。

- `.env`保存在本机，权限0600，Git忽略。I0小样密钥只传给Node/Pi进程。完整语义预填另由Worker进行受预算约束的单次维护调用；当前模型管理功能也将API纳入凭据边界：API保存加密凭据，内部鉴权接口只给有效运行返回冻结版本。前端仅在管理员填写时提交密钥，读取不回填。
- 历史I0小样固定官方`https://api.deepseek.com`、`deepseek-flash`、思考关闭、全部合成材料；完整业务profile另支持原生off/low/high。思考tokens与正式输出共享配置上限和持久用量。
- 原试验最多6次请求，每次输出最多1024 tokens，总预算US$0.05。每次按4096输入和官方高峰未命中价格预留，未知用量保留金额与次数；API重启、run恢复和新会话均不能给试验补额。
- API不提供输入硬截断；用户批准请求体最多2048 UTF-8字节、短文本及一个工具，并逐次核对actual usage。输入超4096或输出超1024会保存真实用量、熔断试验；不把预估称为服务端硬限制。
- 发送许可只领取一次、禁止SDK隐式重试与HTTP重定向。可靠usage先幂等结算再放行模型完成事件；丢失结算回执只重送固定payload。
- 取消先原子保存run、输入、job终态，再通知Pi中止HTTP；晚到业务写拒绝，原模型调用仍可结算，其他会话继续。

```sh
make verify-model-provider
# 已批准小样的首次执行，会付费；拒绝重做已分配过请求的试验。
node tests/runtime/run-deepseek-trial.mjs --run
# 审计保存的官方证据与MySQL，不增加模型请求。
make verify-model-trial
```

小样配置、原试验数据库和结果在忽略的`.local/model-trial/`；保留用于重启和审计，不能删除/改ID来绕过授权。普通`make dev`继续使用本地模拟；显式`python3 scripts/development.py --model deepseek`沿用小样的原数据库和额度，试验到期/耗尽后拒绝新的模型请求。不要把密钥复制到命令参数或报告。

协议测试使用真实Pi SDK与本地MySQL，只将模型端点替换为回环协议服务。它覆盖真实连接取消、错误、缺用量、预算竞争和结算丢回执；官方小样另有证据，两者不能互相替代。

官方依据：[Chat Completions参数](https://api-docs.deepseek.com/api/create-chat-completion)、[定价](https://api-docs.deepseek.com/quick_start/pricing)、[用量与离线分词说明](https://api-docs.deepseek.com/quick_start/token_usage)。历史I0及当前profile的价格版本固定为2026-10-04高峰USD；实际用量以返回usage为准。

### 正常消息的调用与重试规则

正常模拟消息以及显式`budget_mode=request`的数据profile不设累计调用次数、默认累计费用或总时长硬上限；调查、原生摘要、重试、恢复和结果解释共用原scope。旧数字scope保持冻结值，显式试用费用帽仍生效。单次聊天请求超时取冻结配置（旧配置缺省90秒，大窗口配置可为600秒），用户可随时取消，Worker持续续租，不再由调用次数推导整轮截止。

Pi 1.4.0 负责普通调用及摘要的原生重试：首次失败加最多2次重试，连续失败3次停止，成功清零。HTTP SDK层保持零重试；每次Pi重试申请新的宿主许可。Rust按原scope持久保存结果和序号，重启不重置，旧成功回执不能清掉较新失败。明确临时429/500/502/503/504、模型请求超时或连接失败可重试；认证、参数、计费配额、取消、缺失/无效用量、未知宿主许可和结算不确认直接停止。未知费用预留继续保留，不冒充零费用。取消不记为模型失败，也不清掉已有连续失败；进程中断恢复沿原预算，明确取消的运行不能继续。

`infra/model-profile.example.json`为正常配置模板，使用已有128KiB请求体档和持久数据库`data_agent`。复制到本地忽略目录后可交给`--model-profile`；启动器不会自动替换现有配置。`trial_id`沿用既有账本身份字段名，正常模式下仍固定且不可通过重启改配置。正常模式可省略累计`trial_call_limit`和`trial_cost_micros`；管理员显式填写时仍校验相应累计上限。

未声明`budget_mode`或指定`trial`时，历史有限试验的次数、金额与一小时到期保持，重启不能延长。迁移仅允许新正常账本的上限/到期为空，不修改任何旧记录。已有显式小额profile的单请求额度保持；不能把本规则用于给旧试验补额。单次模型超时、一次性发送许可有效期、运行租约均保留，各有不同用途。未建立真实模型服务配置时，默认`make dev`使用mock/builtin/lexical；已有空间配置会被保留，启用的真实聊天模型按其接入配置调用。

### 完整多工具模型验收

`node tests/mvp/run-deepseek-workflow.mjs --check`以回环OpenAI协议和真实Pi/Rust/MySQL检验“调查→SQL→条件补丁修订→显式确认API→查询→解释”和P01–P05原始来源预填/人工保护的共用账本，不会读取.env或访问官方端点。该脚本保留原客户端确认入口；正式Web的聊天执行验证见下方“聊天生成、修订和执行 SQL”。正式`--run`沿用CURRENT记录的有效授权；超出材料或端点授权范围时需新的决定。配置、原数据库和报告持续保存在忽略的`.local/model-workflow/`，拒绝重置已经分配过的额度。新试验配置与旧I0小样完全独立，不挪用/恢复到期额度；授权状态见CURRENT。

Agent读取长文、来源、记忆、Skill和历史采用有界分页，正文页带完整性与下一位置，后续页绑定原版本；管理页面仍可完整编辑。启动候选上下文上限16KB，长期会话找回任务通过历史中的task_id与当前任务读取工具完成。

### 正式模型启动与业务验收

```sh
# 在有效模型授权范围内启动；重启沿用原配置、数据库和剩余额度。
python3 scripts/development.py --model deepseek --model-profile .local/model-workflow/configuration.json
```

启动器保留现有代理设置，并在子进程的NO_PROXY/no_proxy/no_grpc_proxy中追加回环地址，保证Mem0的本机Milvus gRPC连接不经代理。

本机已有工作台时，启动验收会选用独立端口和`.local/checks`运行目录。也可以显式传`--port-offset 18000 --runtime-dir .local/checks/my-startup`，保留现有工作台、身份及平台账本。启动器第一阶段并行拉起平台（及可选 Mem0）、Pi Bridge 与 Web，确认就绪后再拉起 API 与 Worker；Bridge 监听前同步完成环境与上游白名单校验，首个 `/health` 返回后在后台分段预热契约与 Pi SDK（预热失败立即置不健康并退出，业务交付等待预热就绪）。API完成目录初始化后才监听；启动器仅API阶段采用75秒健康等待，平台、Bridge、Mem0和Web仍为25秒，超时继续报失败并关闭本次进程。这是启动等待，不改变查询、租约或模型费用上限；冷库和任意宿主负载未获统一时限保证。

未建立空间模型配置时，持久试验配置的 `profile.model_id` 和 `thinking_level` 提供首次导入的默认值，通常为Flash/off；`.env`只提供本地凭据和端点。数据工作台可按对话选择Flash（off/low/high/max）或Pro（off/high/max），页面分别显示关闭、轻度、深度、最高。当前 Pi 1.4.0 支持这些原生档位，见[官方思考模式](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/)。Flash 配对 `2026-10-04-peak-usd`，Pro 配对 `2026-10-05-pro-peak-usd`；服务端按所选模型固定价格，按原trial与每请求额度计账，切换不增加或重置额度。价格依据[官方价格页](https://api-docs.deepseek.com/quick_start/pricing)，以高峰未命中价保守计账。I0 task配置仍仅支持原Flash/off限制。

输入框选择即时保存到已有对话，新对话在首次发送时保存；每条消息携带当时的选择，原消息的重试、恢复和查询结果解释沿用已持久配置。刷新保留选择，切换模型不丢草稿；主动切换模型时保留仍受支持的档位，否则使用该模型列出的首档；既有选择被管理员停用或移除档位时保留原选择并阻止发送，要求用户重新选择。保存失败回读并提示。Mem0抽取和百炼向量仍沿原辅助模型配置，继承原请求预算，不随聊天模型切换。`GET /models`读取可用目录，`GET/POST /conversations/{id}/model-selection`读取或按 `expected_version` 保存本人设置；普通聊天客户端不能设置价格、限额、密钥或端点；专用管理接口仅对超级管理员开放。

定向检查 `node tests/mvp/check-model-selection.mjs` 使用真实Pi SDK、本地HTTP协议替身、隔离MySQL、合成SQLite及浏览器，覆盖七档、历史、并发、恢复、后台查询和页面保存失败；它不调用官方模型，真实服务试用另记CURRENT。

启动器只从0600的`.env`读取三个`DEEPSEEK_*`配置字段，并清除继承的预填配置。部署初始聊天与语义预填共用profile、端点和持久trial账本；管理页配置只改变聊天接入，维护预填继续使用部署配置。API收到首次导入所需密钥，Worker与Pi Bridge分别收到旧适配及维护调用所需密钥；前端不会读取部署密钥。旧预填环境变量不会把维护调用记到另一份预算。`--model protocol-test --model-profile <本地配置> --model-url http://127.0.0.1:<端口>`仅用于隔离回环验收，不读取`.env`。

`make verify-startup`同时检查默认启动和正式模型路径的回环接线、页面预填与人工保护；不调用官方模型。MySQL集成目标须串行运行，测试期间不得重建它们使用的共享API/Worker二进制。

```sh
make verify-business-acceptance
# 旧兼容接口：保留默认16题；S02先草稿再经按钮确认。
node tests/mvp/run-business-acceptance.mjs --run --model-profile .local/model-workflow/configuration.json --cases S02,S04,S05
# 无费用聊天链：真实隔离MySQL、原生Pi、本地协议替身及同一harness浏览器。
node tests/mvp/run-business-acceptance.mjs --check --interaction conversation --cases S02 --output .local/checks/s02-conversation-protocol.json
# 仅在当前授权覆盖原trial及启动费用时运行一次；文件必须尚不存在。
node tests/mvp/run-business-acceptance.mjs --run --interaction conversation --cases S02 --model-profile .local/model-workflow/conversation-configuration.json --output .local/checks/s02-conversation-official.json
# 只核对保存的业务证据与公开输入哈希，0新增模型请求。
node tests/mvp/run-business-acceptance.mjs --audit
```

聊天代表只支持原 S02 的两条固定自然消息，独立核验实际新草稿 SQL 后才发送明确执行消息，不调用确认 HTTP 接口替代聊天；平台实际 HTTP submit、原 message/query/task/condition/draft/budget、结果读取、流式与正式正文、刷新分别留证。正式解释须区分记录与实体：身份未知不能证明是已知人群之外的新实体，也不能证明多个匿名记录属于不同实体；有依据的已知下界及互斥集合求和仍可说明。协议固定答复只验证链路，真实模型数值通过也不自动表示解释正确。

聊天模式复用原 profile/database，配置须另含 `platformDirectory`（原平台账本目录）及 `modelKeyFile`（该库原模型配置解密文件路径）；只登记路径，不复制或输出密钥。它接回原模型目录，不改服务修订或重建 trial，并记录账本 before/after、本次增量和实际模型派发数。复用前核有效窗口、查询/索引/记忆待办和所有 Worker/Bridge/Pi 执行者；启动本身可能产生费用。默认启动器的工具合同为 1、公共正文策略为 `archive`，本地候选显式传 `--public-content-retention latest_only`。无费用 mock/builtin/lexical 候选不证明 hybrid、Mem0 或真实模型能力。`--output` 在启动前独占创建本次文件，非法路径或既有文件会拒绝；后续只更新该报告。浏览器在本次 `h.close()` 之前验证同库同对话，`keep` 仅保库。原 16 题 `--audit --quality-review` 的完整门槛保持。

业务入口记录S01–S05、B01–B08及B05保存失败变体的适用流程，并用独立SQLite数据核算Q02/Q04/Q05/Q06/Q10。同一入口还可运行P01–P05的初次/再次预填和人工保护，聊天与维护共用原trial账本。回环演示模型只有固定策略，证明宿主工具与流程可用；真实模型的解释、引用和缺口仍须独立审查。达到请求、费用或时间上限时保留已使用账本和未完成题目，不能自动重跑或以模拟输出补齐。Q01–Q13参考SQL及18种错误SQL另由独立验收器核对；不声称已验证全部题的模型生成质量。

订单退款率先确定期间付款的订单集合，再检查集合订单截至快照的全部行退款；不能将分子再限为期内付款行。独立预期使用集合交集，数据变体覆盖同单不同行分月付款和集合外退款。业务语义SQL仅由合成知识允许列表生成；验收参考及数据变体不进入模型输入。

`make verify-official-business`只读取已保存的完整16题Flash/high官方产物与逐题独立判分，检查输入指纹、可靠用量、无未知预留及统计一致性，0新增模型调用。按当前MVP决定，语义质量以原标准报告通过数和失败数，不要求100%；`measurement_complete`仅表示测量完整。两项正例（包括诚实保留语义失败）和11项拒绝反例验证报告规则；缺题、未审、统计不符或过期产物仍不能完成测量。权限、SQL确认和用户隔离等基础工程验收保持。

通用目录的真实代表使用 `node tests/mvp/run-catalog-semantic-sample.mjs --run <获准的独立配置>`：从零构造两张表、关联业务文档和上游字段文档，验证七个语义条目、人工修改后的再次预填及 Pi 实际读取。运行保留模型产物、来源版本和全部调用回执；语义结论仍由独立审查给出，该代表不替代完整16题或千表检索验证。

### 时间、历史和语义目录

宿主环境变量`DATA_AGENT_BUSINESS_TIMEZONE`目前支持`UTC`（默认）和`Asia/Shanghai`。每条消息接收时固定UTC参考时刻和业务时区；重传、跨日恢复、查询结果唤醒均沿用原值。相对日期仍由Pi模型展开，宿主提供可信输入而不猜测用户时间意图。

历史会话按首问题标题搜索、每页100条；对话事件用`before_seq`补旧页、`after_seq`增量读取，已加载历史持续保留。公共语义目录按ID每页100对象，后台刷新保持已推进游标、选择与编辑草稿；每批全部读取收尾后等2秒再刷新，保存/同步期间已有批次时合并补一次。第一页包含完整对象时不在该批重复读同ID详情，其余当前对象和展开的相关对象仍按需读取；离开页面取消读取并忽略晚到结果，真实失败保留已有内容并显示。搜索候选达到工作量上限时返回`search_coverage.state=candidate_limit`，页面和模型明确提示缩小范围；不透露被权限过滤的数量。当前支持百炼Qwen/Milvus组合检索与受限合成千表验证；更广跨业务质量和真实目录仍属I3，实际证据统一见CURRENT。


### Pi 原生会话文件

Agent 会话由 Pi 原生 JSONL 保存在项目 `.local/pi-sessions`（目录0700、文件0600，不入Git）。MySQL 检查点保存精确叶子和小文件引用，完整原始历史及 Pi 摘要仍在原生日志内。启动和备份须同时保留数据库及该目录；不能把目录当作可清理的构建缓存。文件缺失、损坏或引用不匹配会明确失败，不新建会话冒充恢复成功。

旧内联检查点通过当前运行绑定的只读 `/internal/checkpoints/read` 迁移；该接口不接受用户指定的链或文件。初次物化保留原 SDK 会话及条目 ID，恢复仍沿原操作/预算。验证由 `check:bridge` 的40轮/10次原生压缩和 `verify-mvp-regression` 的正式MySQL/API大检查点迁移、状态及授权反例覆盖。

## 7. Mem0个人记忆

正式DeepSeek启动默认启用Mem0；`make dev`仍为无付费的本地模拟模式。Mem0负责原始消息提取和个人记忆检索，Pi继续是唯一Agent循环。Python依赖单独锁定在`apps/memory/requirements.lock`，避免把实验环境作为运行依赖。安装需要可用的 `uv`；`make setup-memory` 使用独立 Python 3.12 环境。

```sh
make setup-memory
# 按 apps/memory/config.example.json 准备忽略的 .local/memory/configuration.json。
# embedding_key_file 指向权限0600的本地密钥文件；不要写入源码或命令行。
python3 scripts/development.py --model deepseek \
  --model-profile .local/model-workflow/configuration.json \
  --memory-configuration .local/memory/configuration.json
```

模型profile必须明确数据库、持久预算身份和模式；旧trial沿用第6节的实际授权，不因换启动目录补额。正常request配置见“正常消息的调用与重试规则”；新配置不自动授权模型付费。提取至少需要4096输出容量，个人记忆所有模型调用都计入原请求或维护profile。端口默认8791，`--port-offset`同时偏移全部服务。启动顺序为平台→API→Mem0→Pi→Worker→Web；启动失败应查本次运行目录日志，不能把侧车缺失冒充成功。

| 数据 | 位置与责任 |
| --- | --- |
| 正式记忆正文、来源、范围、状态与版本 | MySQL，M09唯一写入入口 |
| 索引待办与原预算 | MySQL `personal_memory_index_jobs`；与正式资产同事务 |
| 向量 | Mem0 OSS 2.2.1的Milvus集合；qwen3.7-text-embedding，1024维 |
| 幂等提取、候选提交、调用技术回执及SDK历史 | `.local/memory/state/<database>/<collection>/`内的SQLite文件 |
| 模型次数、预留、实际usage和费用 | MySQL M08原账本；侧车SQLite不代替预算 |

启动器把配置中的collection前缀加上数据库摘要；不同试用数据库隔离，同库同集合重启复用状态目录。禁止两个侧车同时使用同一目录。共享知识与个人记忆均用百炼Qwen 1024维，集合分别配置，不互相替换。本轮不安装可选spaCy实体模型；SDK可能提示未安装，中文记忆提取与向量检索仍由LLM/embedding完成，不据此宣称实体图谱可用。

**已有资产与重建：**启动Worker后，每批最多32条当前启用且目标索引缺失的正式记忆自动排队，人工正文使用`infer=False`。页面显示索引待处理/完成/失败。索引丢失或需要重建时，停止本次应用、在本地配置使用新的collection前缀，再以同一数据库和有剩余额度的原profile启动；新集合及新技术回执由MySQL正文重建。旧资产版本、旧队列、旧账本保留。不要删除旧预算、改已使用trial_id或把未知作业清成未调用来“重试”；预算耗尽时另行明确维护额度。停用/删除立即禁止采用，异步清理不等于物理抹除全部历史。

**失败与重放：**完整原始消息先通过引用和权限检查，再交Mem0。候选只有MySQL成功保存后才可检索。首次HTTP提取回执丢失仅按同operation接回一次；未知模型请求不自动重发，包含SDK内部batch fallback。索引失败可按相同任务恢复，旧版本不能覆盖新状态。检索服务暂不可用时返回`directory_fallback`，仍可读正式目录；提取失败不能宣称记忆已保存。

**预算估算：**Flash按冻结高峰未命中价格；百炼标价¥0.5/百万token，M08按US$0.10/百万token保守预留，price_version=`2026-10-05-qwen-cny-usd-ceiling`。报告同时保留用途及usage；估算不代表账单或实时汇率。每次LLM和embedding分别计数，成功usage先结算，内容验证失败不退掉真实费用。

```sh
make verify-memory       # 真实Rust/MySQL/Worker + 受控网络替身；不付费
make verify-contracts    # 包括WorkspaceContext的记忆检索状态
```

公开HTTP仍是`/assets`和已有启停删除接口，增加可选`memory_index_state`。新内部`/internal/memory/model-calls`及侧车`/extract`、`/index`、`/search`均使用同源Schema和内部token，详见[个人资产模块契约](architecture/knowledge-modules.md#正式mem0接缝同源契约)。服务凭据只给承担调用的进程；共享embedding凭据文件供Rust API/Worker读取；Mem0凭据只供侧车读取。页面与公开报告不接收密钥。上述命令的替身通过只证明工程边界，真实模型试用和内容评分须另列证据。

## 语义纠错协作验证

`node tests/mvp/check-semantic-governance.mjs --case GOV01` 至 `GOV05` 验证授权、平台查询拒绝、状态机、并发事务及隐私；`node tests/mvp/check-semantic-governance-browser.mjs` 走两个用户的实际页面流程。均使用隔离数据库与合成资料，不调用官方模型。

- 启动迁移增加 `semantic_ownership`、`semantic_owner_operations`、`semantic_corrections`、`semantic_correction_operations`。历史 `semantic_change_proposals` 保留私人归属，升级不转公开。
- 表/字段负责人不能在本系统直接指定；变更 mock 目录后点击“同步来源”。无维护人字段、明确 null 或权威目录移除会撤销同步的维护权。负责人变更只在完整目录校验结束后，与同步成功回执同一事务生效；中途或最终事务失败不改变旧负责人及创建资格。来源元数据仍逐表导入，不承诺平台变更即时生效。
- 独立人工创建的指标、文档、术语和关系默认由创建者负责；超级维护者可在对象页面“指定负责人”调整归属。系统导入与预填无可信人工创建者时保持未指定，录入者和最后修改者单独保存。
- 提交者能修订未生效建议；修订后重新待审，之前的接受不再有效。旧语义版本、旧建议修订或过期依据必须重新核对，不自动套用到新版。
- 超级维护者配置仅控制 Data Agent 内部语义动作。平台资料读取目前仍使用 demo 空间的模拟范围；查询拒绝由独立平台 mock 测试，真实 Datasight ACL、身份目录和及时撤权待实际接入。

### 创建者归属升级

`202610070001_creator_ownership.sql` 给创建资格查询补索引，并回填此前未指派且首版有明确人工录入者的独立对象。已指派、撤销、系统导入与预填不重分配。API 与 Web 需一同更新：`SemanticAccess` 新增必填 `can_create`，创建请求取消 `maintainer_id`（提交该字段会校验失败）；负责人调整继续使用已有管理接口。表交接后失去全部表维护关系者不能新建，仍可维护其已创建对象。新建按钮和服务端均使用当前创建资格。

### 角色边界修复验证

`check-semantic-role-boundaries.mjs --case sync|members|directory` 分别验证完整同步生效、负责人转交成员校验及管理目录；`check-semantic-role-boundaries-browser.mjs` 验证停用后离页找回、重新启用、成员选择、关联详情和宽窄屏。均在 `tests/mvp/`，使用隔离 MySQL 与合成平台，不调用模型。

`GET /semantic-members` 仅供超级维护者读取本空间有效用户 ID，不返回登录凭据；当前名单来自已加载的开发登录配置。转交用例在写入前核对同一目录，不存在或跨空间目标返回 `invalid_input`，空值仍表示撤销。正式身份目录接入不在本轮。

`GET /knowledge?directory=all|maintained` 按名称、状态及游标分页；`maintained` 使用当前对象负责人关系。`state=enabled|disabled` 仅用于管理目录，省略时包含两者，删除对象始终排除。原 `/knowledge?q=` 的语义召回规则保持。

## 试用修复与 Skill 验证

启动器输出 service、stage、elapsed 和本次 runtime 的日志路径；Mem0 区分导入/SDK构造/监听，Pi 区分模块加载/监听。健康检查仍以完整初始化完成为准。默认等待 25 秒；遇到超时应先读具体阶段，不能用提前就绪掩盖未完成初始化。

空空间首次启动导入合成样例；已有资料的重启保留持久版本。修改资料包后通过 `/source-syncs` 手动同步，再查看整理与索引进度。目录文件变化只重分析实际变化的候选及受变化来源影响的对象，不给未变对象升版或重复排预填。`node tests/mvp/check-source-upgrade.mjs --case catalog-restart` 在隔离合成库验证这条流程。

当前空间公共 Skill 从“我的积累”中明确发布，负责人维护，其他成员可选用和提建议。个人资产默认保持私人，发布预览不复制来源备注。附件仅接受受控文本，不能执行脚本。SQL 仍须按具体版本确认。

相关验收：`check-shared-skills.mjs`、`check-conversation-skill-selections.mjs`、`check-native-skills.mjs` 和 `check-workspace-feedback-browser.mjs` 位于 tests/mvp。真实试用命令为 `node tests/mvp/check-skill-dogfood.mjs --real`，只沿用既有获准本地配置与预算；新机器先配置现有启动器所需依赖，不能以新试验 ID 绕过额度。测试不包含 Datasight 真实接入。

### 资产维护与结果核对

当 Skill 的知识依赖改版，保存或选用可能返回 `stale_knowledge`。在“我的积累”中按以下顺序处理：

1. 打开该资产的编辑窗口，在“引用的资料”中查看业务名称、是否有更新及当前正文。公共 Skill 由负责人或超级维护者维护。
2. 核对新版内容和适用范围后，勾选确认并点击“采用核对后的最新内容”。如果方法已不再依赖它，可以明确移除，同时检查正文、范围和附件；移除的引用不再参与失效检查。读取失败时可重试，原路径消失时不能直接替换为另一字段。
3. 保存修改。编辑期间若知识再次改版，服务端仍会拒绝旧引用；重新读取并核对后再保存。提交前关闭编辑会丢弃草稿；关窗不会取消已经提交的保存。
4. 回到原对话，重新选用保存后的 Skill 版本。私人修订和空间公共副本分别维护，原对话的选择不会自动升级。

名称、正文、范围、附件或依赖改变后，旧“已核对”标记会取消。用户可重新核对后勾选，也可保存未核对资产。

| 页面反馈 | 如何处理 |
| --- | --- |
| 已保存或发布成功，但列表未能更新 | 点击“重新加载列表”；只重试读取，已收到的成功回执继续有效 |
| 关窗后提示某资产“未收到成功回执” | 点击“核对已提交记录”，读取列表并核对名称、版本及内容；不能据此断言服务端未写入 |
| 同一保存或发布窗口中回执丢失 | 保持相同内容重试，沿用原操作标识；关闭后点击“新增”表示另一条新资产 |

编辑窗口和发布窗口各自接收原操作的反馈；新草稿、当前分类及换用户后的页面不受旧回执影响。界面恢复不会放宽服务端权限或版本检查。

相关浏览器检查可在本项目基础服务启动后串行运行，均使用隔离数据库与合成资料，应用模型调用为 0：

```sh
node tests/mvp/check-asset-mutation-browser.mjs
node tests/mvp/check-asset-dependencies-browser.mjs
node tests/mvp/check-asset-editor-browser.mjs
```

结果与覆盖边界见[资产维护补充审计](research/asset-maintenance-audit-20261008.md)。


### 当前试用界面

- **工作台**：SQL与结果在对话中呈现，用户直接聊天补充、纠正或要求执行，Agent结合上下文判断归属，确有歧义再询问。代码框右上可复制SQL及参数；结果完成自动展示。已替代且未执行的旧稿默认折叠；运行中的查询保留“停止”。未发送的输入在刷新或切换对话后保留。
- **查看口径依据**：点击SQL下方的指标或文档，在原对话上打开资料窗口。顶部“返回对话”或 Esc 关闭窗口，回到刚才点击的依据和阅读位置；输入草稿、SQL展开、结果视图及表格滚动位置保留，后台查询继续运行。资料内打开编辑窗口时，Esc先关闭编辑窗口，再次按下才返回对话。
- **选用分析方法**：直接进入“我的Skill”，也可切换“空间公共Skill”；明确选用后回到原对话，未发送的文字保留。“我的积累”普通入口仍可管理记忆与纠错。
- **语义管理**：切换“我负责的对象”只查看自己负责的内容。当前样例表的负责人仍由 Datasight mock 同步；空目录不会继续显示先前的表。资料名称用于选择关联和纠错依据。
- **业务文档**：打开一篇完整文档，使用“编辑文档”修改全文，包括标题、序言和章节。一次保存核对全体版本；发生冲突保留草稿。全文读取不截断，单次保存上限10万字符，超限在编辑时提示并保留草稿。旧的后台分段引用继续有效地参与权限和版本检查。
- **我的积累**：新增Skill可从三个示例开始，再改写内容和适用范围。文本附件使用英文名称（例如 `report.md`），目录前缀由页面补齐；保存之后仍需明确选用。字段变化会撤销旧核对标记。

默认可执行合成平台包含28张`syn_`语音链路表，详见[资料说明](sources/cockpit/README.md)。历史零售五表仅供已有回归。语义目录中不同来源的记录数不等于实际表数。没有把同名但来源不同的对象自动合并；千表与真实 Datasight 仍需单独接入验收。

本轮针对性验证入口：`check-message-markdown.mjs`、`check-conversation-experience-browser.mjs`、`check-knowledge-experience-browser.mjs`、`check-asset-experience-browser.mjs`。`check-experience-regressions.mjs`复跑原资产、语义协作与管理按钮的受影响流程；命令均位于 `tests/mvp`，使用隔离数据，不修改试用库。完成状态与结果只以 [CURRENT](CURRENT.md) 的本增量记录为准。

## 聊天生成、修订和执行 SQL

以下为真实模型的交互方式；默认mock只演示达成率草稿、执行及两个说明入口。

1. 提问“查2026年9月语音任务达成率”，查看SQL和参数，当前不会取数。
2. 发送“按车型分组”，SQL更新，仍不执行。
3. 发送“执行上面这条”，查询完成后自动显示结果与实际执行SQL，达成数、分母和百分比分列。
4. 也可发送“改成8月，再执行”，同条消息完成修订及执行；“只改成8月”则只展示新稿。

可以粘贴自己的SQL及参数要求执行，也可直接引用上文。代码框右上复制包含SQL和以JSON注释标明的绑定参数；这些值由Agent读取，外部客户端需自行绑定。指代不明时Agent先问清楚。运行中“停止”只作用于该查询，取消完成以平台回执为准。

每条排队或运行中的SQL卡片右上角都有“停止”。发出请求后显示“正在停止查询”，等待平台确认期间暂时禁用重复点击，聊天和其他查询保持可用。平台暂时不可用时说明仍在核对，不把未知状态显示成已停止；平台确认后再显示取消状态和“查询已停止”通知。“停止生成”用于当前Agent回复，与停止具体SQL分别处理。

查询很快完成时也只统一解释一次：Pi提交本消息所需查询后结束本轮，等待已有结果通知续接。`get_query`在确认来源消息及其恢复轮内只返回真实状态，成功结果由系统交付轮读取；后续用户追问可以再次查看结果。Web结果表格仍在查询成功时自动展示。

服务端`execute_query`绑定当前真实用户消息及SQL/条件版本，首次确认后消息不可撤回；权限、只读、知识有效性、并发阻塞和稳定操作身份继续校验。历史HTTP确认接口保留供显式客户端使用，Web已移除按钮入口。新迁移`202610090001_query_message_authorization.sql`绑定执行消息，`202610090002_message_body_capacity.sql`与`202610090003_sql_text_capacity.sql`分别支持32,000字符消息和24,000字符SQL的多字节存储，由API启动时执行；更新后需重建并重启API、Worker和Pi进程。现有构建若未检测到新增迁移文件，先执行`touch crates/data-agent/src/persistence/mod.rs`再重建，使嵌入迁移重新编译。

多份已展示SQL可在同一用户消息中明确授权，Pi通过`execute_query.queries`一次提交完整集合；本地确认同事务，平台执行分别跟踪。模型收到的query ID只用于工具调用，用户仍使用业务名称和自然指代。目标开始独立变更时可用任务`split`迁移指定开放题；方法草稿允许引用同会话不同任务/历史条件的有效依据，当前草稿条件变更仍会失效。

成功且结果可读的结果解释通过`present_analysis_answer`引用实际单元格、统计、参数及快照元数据。数据回合会先展示工具进度与结果卡片，来源答案在finish事务重新核验并正式保存后显示；失败、取消、结果不可用、普通概念或纯保存不强制套模板。绑定检查不证明所有自然语言推理正确，真实模型质量仍以本轮报告为准。

记忆回归同时检查真实工具SDK身份、无SDK的启动检索和后台索引三种绑定。`memory_index_state=failed`与正文保存成功分别报告；目录回退能找到名字不代表语义索引可用。旧失败/unknown不能笼统重置，只有已核实未发送的具体作业才沿原身份和预算恢复。

定向验证：`node tests/mvp/check-conversational-query.mjs`、`node tests/mvp/check-conversation-experience-browser.mjs`。真实Flash试用使用`node tests/mvp/run-conversational-query-trial.mjs --run`，会调用模型，只发送合成资料并保存独立账本和记录；普通验证不自动调用。
