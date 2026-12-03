<div align="center">

<img src="assets/banner.webp" alt="Utopia" width="820">

</div>

# Utopia

<div align="center">

[世界观](#项目的世界观) · [快速开始](#快速开始) · [功能](#功能) · [路线图](#路线图)

[![Stars](https://img.shields.io/github/stars/deeplethe/utopia?style=flat-square&label=STARS&labelColor=161B22&color=FFC220&logo=github&logoColor=FFFFFF)](https://github.com/deeplethe/utopia/stargazers)
[![License](https://img.shields.io/badge/LICENSE-APACHE%202.0-3FB950?style=flat-square&labelColor=161B22)](LICENSE)
[![Rust](https://img.shields.io/badge/BUILT%20WITH-RUST-F74C00?style=flat-square&labelColor=161B22&logo=rust&logoColor=FFFFFF)](https://www.rust-lang.org)

[![Official site](https://img.shields.io/badge/OFFICIAL-UTOPIA.BI-FFFFFF?style=flat-square&labelColor=161B22&logo=safari&logoColor=FFFFFF)](https://utopia.bi)
[![Container](https://img.shields.io/badge/GHCR-DEEPLETHE%2FUTOPIA-2496ED?style=flat-square&labelColor=161B22&logo=docker&logoColor=FFFFFF)](https://github.com/deeplethe/utopia/pkgs/container/utopia)
[![Discussions](https://img.shields.io/badge/DISCUSSIONS-8957E5?style=flat-square&labelColor=161B22&logo=data:image/svg%2Bxml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxNiIgaGVpZ2h0PSIxNiIgZmlsbD0iI0ZGRkZGRiIgY2xhc3M9ImJpIGJpLWNoYXQtZG90cy1maWxsIiB2aWV3Qm94PSIwIDAgMTYgMTYiPgogIDxwYXRoIGQ9Ik0xNiA4YzAgMy44NjYtMy41ODIgNy04IDdhOSA5IDAgMCAxLTIuMzQ3LS4zMDZjLS41ODQuMjk2LTEuOTI1Ljg2NC00LjE4MSAxLjIzNC0uMi4wMzItLjM1Mi0uMTc2LS4yNzMtLjM2Mi4zNTQtLjgzNi42NzQtMS45NS43Ny0yLjk2NkMuNzQ0IDExLjM3IDAgOS43NiAwIDhjMC0zLjg2NiAzLjU4Mi03IDgtN3M4IDMuMTM0IDggN001IDhhMSAxIDAgMSAwLTIgMCAxIDEgMCAwIDAgMiAwbTQgMGExIDEgMCAxIDAtMiAwIDEgMSAwIDAgMCAyIDBtMyAxYTEgMSAwIDEgMCAwLTIgMSAxIDAgMCAwIDAgMiIvPgo8L3N2Zz4%3D)](https://github.com/deeplethe/utopia/discussions)
[![Built by DeepLethe](https://img.shields.io/badge/BUILT%20BY-DEEPLETHE-2D333B?style=flat-square&labelColor=161B22)](https://github.com/deeplethe)
[![English](https://img.shields.io/badge/LANG-ENGLISH-DA3633?style=flat-square&labelColor=161B22)](README.md)

<a href="https://trendshift.io/repositories/159739?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-159739" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/159739/daily?language=Python" alt="deeplethe%2Futopia | Trendshift" width="250" height="55"/></a>  <a href="https://trendshift.io/repositories/159739?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-159739" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/159739/weekly?language=Python&v=2" alt="deeplethe%2Futopia | Trendshift" width="250" height="55"/></a>

</div>

**由 [DeepLethe 深纪元](https://deeplethe.com) 构建的企业知识世界模型。** 它是首个基于本体的被动学习、自我治理的开源知识工程基座——有别于知识图谱或向量知识库，该项目将时间感知与本体论融入了系统底层，根据传入的语料演进知识体系，基于本体论进行冲突检测、知识推理、智能决策。支持离线部署，快速建立企业知识基座、可信决策中枢、合规审计中枢，推进企业的智能化落地。

> 请注意，我们不愿意将项目定义为 Palantir 的开源尝试，而是一种**自底（知识治理）向上（可信智能决策与推演）的企业智能新思路**。

---

<!-- 视频：把 mp4 拖进任意 issue/PR 的评论框，GitHub 会返回一个
     https://github.com/user-attachments/assets/xxx 链接，
     把那个链接单独一行粘在这里即可自动渲染成播放器。 -->

<div align="center">

https://github.com/user-attachments/assets/aa226443-75de-437e-bd80-88e592ed8457

</div>

---

## 项目的世界观

我们给它取了一个稍显浪漫的名字——**Utopia（乌托邦）**。托勒密的地心说曾在很长一段时间中被视为真理，后来被哥白尼、开普勒、伽利略与牛顿一步步证伪。现在回过头来看，我们记住的不止是「日心说是对的」，而是这段历史如何发展。

不同于现有向量知识库、知识图谱工作追求当下知识的正确，Utopia 的设计初衷之一是记录完整的认知变化历程。工程上实现为**双时态知识图谱**。在决策复盘时，该系统可以拿到完整的决策过程与依据。为了提升可用性，我们基于公开的企业信息、教育、金融、法律、科研等领域语料库做了大量迭代。时态能力只是其中一面，如何接纳知识、如何推演未来、如何让逻辑约束行动，见 [utopia.bi/philosophy](https://utopia.bi/philosophy)。

## 适用场景

Utopia 能解决什么问题，按人带着来的那个问题来说。除注明外都是现在就能用的；每一条都需要配一个对话模型，拿不准的地方都留给人在审核里定。

| 谁、什么问题 | 输入 | 问什么，得到什么 | 比检索和 RAG 多出来的 |
|---|---|---|---|
| **合同链。** 法务或采购，一份主协议被多次修订。 | 主协议和历次修订，PDF 或 Word。 | *2024 年 3 月 15 日适用的付款条款是什么，当事方是谁？* 那一天生效的条款、它来自哪次修订、原句。 | 每条事实带着它成立的时间和出处；后来的修订关闭前一条，而不是覆盖。[合同语料](scripts/bench/corpora/contracts/README.md) 就是这个场景，附带它必须答对的问题。 |
| **谁在什么时候担任什么。** 人事、财务、科研里会变的记录：交接、更正、重述。 | 公告、纪要、申报文件，按写下的日期。 | *2023 年二季度谁负责 X 项目，当时我们对它的认识是什么？* 那段时间的负责人，以及分开给出的、当时库里知道的内容。 | 两根时间轴：事情何时成立，库何时得知。一次更正链回它替换的那条。[时态问答 bench](scripts/bench/README.md) 量的就是这个。 |
| **读库的智能体。** 用 Claude Desktop、Cursor 或自建 agent 的工程、运维团队。 | 已有的知识库；agent 用限定到这个库的令牌通过 MCP 接入。 | *某实体在某天的事实；两个东西之间的路径；上周变了什么。* 带稳定标识和证据的结构化答案；agent 想写入的东西先交给人。 | 读到的是带类型和日期的事实，不是段落；写入是提议。[MCP 指南](web/src/docs/mcp.md) 列了全部工具。 |
| **来自系统的观测。** 机器人、监控、安全工具：系统自己知道看见了什么、在什么时候。 | 一次观测一次推送，直接用抽取契约，带观测时间。rc7 新增。 | *这个物体 08:05 在哪，现在在哪？* 那一刻成立的值，以及它所依据的那次观测。 | 系统和图之间没有模型；函数型属性在后一次观测到来时关闭前一个值。[走通示例](docs/walkthrough.md) 用 `curl` 把这条路从头跑到尾。 |

走通示例是看完整路径最短的办法：样例数据、摄入、提问、带证据的回答，以及这个库做不到的事。

## 功能

系统由 Rust 二进制和 Postgres 服务组成。我们通过 pgvector 和队列表设计减轻了技术栈和服务依赖的负担。

| 能力 | 亮点 |
| --- | --- |
| **完整应用** | 系统控制台 · 图谱浏览器 · 在线本体工作台 · 开箱即用 |
| **文档接入** | 支持多种文档（pdf、md、html、ppt、word、excel）· 扫描件和图片由 MinerU 或火山方舟视觉模型识别，录音由会标注说话人的转写模型读取 · 网页、RSS、GitHub、Jira、Notion、WebDAV、S3 兼容存储定时同步 |
| **混合检索** | Tantivy · pgvector 向量 · RRF 融合 · chunk 溯源 |
| **双时态图谱** | 知识时态+溯源时态 · 支持任意时刻图谱 · 知识变更链 · 边节点化 |
| **AgentHarness · AgenticRAG** | 应用本身具备 harness 能力，可通过对话调用系统完整功能 · 内置智能体包含多种工具，支持多轮工具调用与对话 |
| **MCP 接入** | 提供 MCP server，允许 Claude Desktop、Cursor、Workbuddy 等 agent 框架接入，支持细粒度权限控制 |
| **内置本体包** | 内置 schema.org · W3C Org · PROV-O · FOAF · IOF Core · 不断扩展中 · [我想申请对自己的行业进行额外支持](https://github.com/deeplethe/utopia/issues/new?labels=enhancement&title=Ontology%20pack%20request) |
| **语义抽取** | 实体、关系与时间归一化 · 事实强制带证据引句 · 向量与本体召回加 LLM 裁决自动消歧，可追溯可撤销 · 随文本自动提出本体修订方案 |
| **知识派生与推理** | 时态 Datalog · 前向链 · 本体公理编译 · 派生路径追溯 · 基于 Rust 自建轻量推理引擎 |
| **冲突检测** | 时态冲突 · 自反、反对称、传递环、基数违规 · 本体自身缺陷 · 可撤事实、可改公理、可认可并存 |
| **人工审核与审计台账** | 低置信抽取、待合并候选自动进入审核队列 · 记录每一次操作的用户、时间、变更快照，用于合规审计 |
| **Agent 自动裁决** | Agent 基于常识和业务文档自动进行裁决，低置信裁决会进入人工审核队列，人的决策会被记录，用于调优 Agent，形成反馈进化 |
| **智能映射与问数** | 选定数据库和知识库，智能体自动探索并建立映射关系 · 基于 Ontology2SQL 的问数 · [在 BIRD Mini-Dev 上取得 SOTA（最佳成绩）](https://github.com/bird-bench/bird-bench.github.io/pull/218) |
| **模型接入** | 任何 OpenAI 兼容端点 · 支持本地部署模型 |
| **多用户多知识库** | 以知识库为单位的角色与权限设计，支持系统管理员、用户，知识库管理、编辑、访问权限分级 |
| **[决策智能（开发中）](#路线图)** | 决策记录 · 认知与决策过程回放 · 情景叠加推理 |

## 快速开始

依赖：Docker（本地开发另需 Rust 1.85+、Node 20+、pnpm）。

预构建镜像同时发布 `linux/amd64` 与 `linux/arm64` 两个平台，在 x86-64 主机和 Apple Silicon、AWS Graviton 上都原生运行。`0.1.0-rc7` 及之前的标签只有 amd64。

通过预构建镜像快速启动：

```bash
git clone https://github.com/deeplethe/utopia.git
cd utopia
docker compose --profile app up -d
```

打开 http://localhost:1516 注册 —— 第一个账户自动成为管理员，同时系统会创建所有人可读的公共知识库。抽取业务文档前，请先在「管理 → 模型」里配置模型端点（chat 与 embedding）。

数据库口令（`.env` 里的 `UTOPIA_DB_PASSWORD`，默认 `utopia`）在数据卷首次初始化时写入。已经跑起来的部署要改口令，得同时改库里那份——`docker compose exec db psql -U utopia -c "ALTER USER utopia PASSWORD '<新口令>'"`——或者 `docker compose --profile app down -v` 从头来过（会删掉全部数据）。

或者从源码构建：

```bash
docker compose -f docker-compose.yml -f docker-compose.build.yml --profile app up -d --build
```

Kubernetes 上可用社区维护的 Helm chart，见 [`deploy/chart`](deploy/chart/README.md)。

### 本地开发

```bash
# 1. 启动数据库（pgvector 版 Postgres）
docker compose up -d db

# 2. 启动后端（自动跑迁移，默认 :1516）
cargo run -p utopia-server

# 3. 启动前端（:5173，/api 代理到后端）
cd web && pnpm install && pnpm dev
```

## 路线图

- [ ] **决策推理**：计算约束条件，决策复盘
- [ ] **业务规则**：由人写下、作用于实体属性事实的规则（阈值、类别集合），把实体归类为一条带前提的派生事实，规则与前提就是它的解释（[#277](https://github.com/deeplethe/utopia/issues/277)）
- [ ] **执行校验层**：对 Agent 的调用进行本体规则与符号逻辑校验
- [ ] **问数与映射添加数据湖仓支持**：Iceberg / Delta Lake，以及 Databricks、Snowflake、MaxCompute 的映射探索与 Ontology2SQL 支持
- [ ] **更多数据源**：飞书连接器
- [ ] **精确到时刻**：在年 / 月 / 日之外加一档 `instant` 精度，给那些本来就带时间戳的来源——现在连接器按 UTC 截到天，跨午夜的事件会差一天
- [ ] **MCP 上的 Agent 记忆**：补齐 episodes 写入、retrieve 端点与 MCP 服务器
- [ ] **企业化**：OIDC SSO、备份恢复命令、10 万文档级别的性能基准

## 当前状态

Utopia 仍处于 **v0.1**。数据库 schema 会随版本演进，迁移只前滚、不提供回退 —— 生产环境请用 `UTOPIA_IMAGE` 锁定具体版本，并在升级前备份数据库与 `data` 目录。有些迁移会在大表上建索引，建完之前挡住这些表的写入；迁移文件开头会写明，大库升级时最好预留一段停写时间。

公网部署前请阅读 [SECURITY.md](SECURITY.md)。

## 社区

- 💬 [Discussions](https://github.com/deeplethe/utopia/discussions)：欢迎讨论，分享使用经验，发表评价
- 🐛 [Issues](https://github.com/deeplethe/utopia/issues)：任何 bug 或设计问题、需求
- 🤝 [Contributing](CONTRIBUTING.zh-CN.md)：开发环境、提交前的检查、DCO 签名
- 🔌 [Ontology2SQL](https://github.com/deeplethe/ontology2sql)：本文提到的本体驱动的 Text-to-SQL 方法

## License

[Apache-2.0](LICENSE)
