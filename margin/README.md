# 网关签名账单与毛利核对

`commerce-margin` 对同一 PostgreSQL 只读快照中的网关派发、计量、钱包扣款和原价逐笔复核，生成单账户 USD 报表。它不发起推理、扣款或付款，默认模式不写入 Commerce 账簿。财务人员使用的另一个入口见 [批次协议](POST.md)。已确认成本表示本次对账认可的账单费用，不证明已付款。

## 运行边界

- 由可信服务进程固定控制文件、账单文件和只读 `DATABASE_URL`，只允许查询方提交标准输入。控制文件必须由运营方独立配发并保护。能替换这些文件或连接信息的用户具有运营权限。
- 本地配置以部署标识 `realm`、账户和查询公钥限定访问。请独立核实公钥归属。没有对接外部身份提供方、密钥撤销服务或组织管理。签名查询可在有效期内重复只读执行，须保护传输和输出。
- 仅处理专属该账户的完整账单。每渠道每期一份。混合客户账单、跨期重试、未知账期、空快照或超过 4096 次派发须先人工复核。程序不向查询方展示未匹配的外部行，以防泄露其他客户信息。运营方可用交付包 `docs/reconciliation.md` 的全库工具独立排查。
- 账期是本地登记派发的 UTC 毫秒半开区间。按最后一次派发选入请求，要求该请求的所有尝试都在本期。只读快照不能证明账单无漏项，须待相关事务结束后再验。此报表核对账户收入与采购费用，不替代全库钱包检查和银行对账。

## 三种输入

以下是协议字段说明。所有签名均为 Ed25519，公钥、签名和 SHA-256 摘要使用小写十六进制。签名覆盖对应 JSON 字符串解码后的原始 UTF-8 字节。不能调整空白或重排字段。

1. `CONTROL.json` 上限 1 MiB。对象含 `account`、`realm`、`reader_key`、`from_ms`、`until_ms`、`suppliers`、`reviews`。有失败费复核时还须提供独立的 `reviewer_key`。每个供应商对象含 `supplier`、`channel`、`statement_id`、`public_key`、`from_ms`、`until_ms`。起止时间必须与控制文件相同。
2. `STATEMENTS.json` 上限 8 MiB。数组按 `suppliers` 顺序提供 `burncloud.supplier.v1` 的签名信封，每个对象含 `action`、`statement`、`signature`。格式与网关 `relay-reconcile` 一致。单内行号唯一，整个报告内派发号唯一。
3. 标准输入上限 8192 字节。对象含 `query` 和 `signature`，查询人签名覆盖 `query`。其内容是 JSON 对象的原始文本，字段为 `schema`（固定 `burncloud.margin.v1`）、`realm`、`account`、`currency`（固定 `USD`）、`from_ms`、`until_ms`、`expires_ms`。查询与授权范围必须完全一致，查询到期时间须晚于当前时刻且剩余不超过 300 秒。签名验收前不读账单或数据库。

`reviews` 默认为空数组，必须显式提供。每条复核含 `decision` 和 `signature`。由独立财务人员核准失败费用后用单独密钥签署 `decision` 文本。其 JSON 字段为 `schema`（固定 `burncloud.failed-charge.v1`）、`account`、`realm`、`supplier`、`trace`、`reference`（本报表内唯一复核号）、`statement_sha256`（原始账单文本摘要）。只有签名有效且响应明确为上游拒绝时才确认该行。复核不可用于本地拒绝、未知派发或正常服务。没有跨运行的审批流水库。

## 输出和复验

报表按 `customer`、`requests`、`models`、`channels` 汇总，逐次记录在 `attempts`。每个请求仅末次派发计一个订单，只有实际服务渠道可获收入。金额均为纳美元十进制字符串。来自同一请求的失败费用计入对应失败渠道并列入 `failed_cost_nanos`，该项已包含在已确认成本中。没有同口径计量的尝试不估价。

- 退出 0 表示本次范围内的成本均已确认。明确拒绝且完整签名账单未列费时，按本地协议记零。
- 退出 2 表示仍有待核尝试。缺账单、成功请求缺行、缺少失败费复核或模型、计量、采购金额差异都会使相应汇总的 `actual_cost_nanos` 和 `profit_nanos` 为空。已核实渠道仍可单独查看。
- 退出 1 表示授权、证据、数据一致性、范围或运行错误。请丢弃输出。

已构建时，由受信服务调用如下命令。

```bash
commerce-margin CONTROL.json STATEMENTS.json < QUERY.json
```

在离线开发环境已配置 Rust、PostgreSQL 和 OpenSSL 后，从交付包根目录构建并运行本地验收。脚本仅在隔离数据库和环回网关上使用临时密钥及测试账单，不需要真实供应商凭据。

```bash
export ROOT="$PWD" CARGO_TARGET_DIR="$PWD/target" CARGO_HOME="$PWD/.local/cargo"
cargo build --offline --locked --manifest-path src/commerce/Cargo.toml --features reports --bin commerce-margin
cargo build --offline --locked --manifest-path src/router/Cargo.toml -p relay-server --bins
bash bin/postgres python3 -B bin/commerce13.py
```
