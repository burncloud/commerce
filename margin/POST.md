# 财务批次导入

在 Commerce 目录执行 `cargo build --offline --locked --features reports --bin commerce-margin`。使用只读的 `DATABASE_URL`，将私有目录和控制文件固定在可信本地财务进程中。运行 `commerce-margin --post CONTROL.json BOOK_DIR < PROOF.json`。控制文件、账簿目录和数据库连接不可由报表用户选择。使用独立、权限为 0700 的私有本地目录，设置 `umask 077`。完整示例见交付包的 `bin/commerce14.py`。

## 输入

- 控制文件含 `scope`、`bank_key`、`finance_key`。scope 与只读报表的控制字段一致，reviews 为空数组。财务、银行、普通读者和供应商使用独立 Ed25519 密钥。生产密钥归属和授权由运营方核验。
- PROOF 为 `{"query":"…","signature":"…"}`。财务签名覆盖 query 字符串的 UTF-8 字节，签名、公钥与摘要均为小写十六进制。query 中的 schema 是 `burncloud.post.v1`，control_sha256 为控制文件精确字节的 SHA-256，currency 为 USD。expires_ms 至多在运行时间后 300 秒。posted_ms 是本次确认发票的默认记账时间。report_from、report_until 为报告起止 UTC 毫秒，含起点，不含终点。
- 可在财务签名覆盖的 query 中提供 `invoice_times`，格式为 `[[invoice_key, at_ms], ...]`。键采用下文 Settle.invoices 的摘要算法。每个键须唯一且匹配本次确认的发票。记账时间不得早于服务时间或晚于 posted_ms。未列出的发票使用 posted_ms。补录迟到发票时，给已入账的发票指定原记账时间。已入账发票仍须逐字段一致，新发票仍须处于开放账期。
- query 中 contracts 为 Contract 数组，side 用 Sale 或 Purchase。销售 price_version 必须等于请求原售价版本，采购 price_version 必须等于关联折扣版本。按服务时刻、渠道、模型选唯一版本。未应用折扣时使用已有价格源的 pricing:no-discount 标识。
- statements 是只读协议的完整签名账单数组编码成的 JSON 字符串。按每渠道一份、每笔订单一次成功派发核验。多次尝试或失败收费请走独立毛利查询和人工分摊，程序拒绝将其合并入账。
- bank 是同形签名对象，改由银行测试签发方签名。其 query 含 schema 为 `burncloud.cash.v1`、realm、account、currency 和 movements。流水与分配指令按依赖顺序使用 Movement 的外部标签 JSON 编码，金额为整数纳美元。Settle.invoices 每个元素是数组 [supplier,channel,statement_id,line] 的紧凑 JSON 字节的 SHA-256。回执号需带签发方命名空间。整个过程不发起任何转账。

## 输出和限制

退出 0 表示该次提交的完整账簿证据一致。退出 2 表示已导入可验证单据，仍有待核估算或差异。缺少已声明账单文件、签名异常、账簿冲突等退出 1。校验结束后按摘要保留签名输入，未匹配外部行无本地请求号。来源文件独立于本地账簿，发现文件不表示入账成功。原子发布后发生输出或同步错误时回读并按原单号、原金额及原记账时间重试。过期需重新签名。changes、opening、closing 和 due 仅覆盖报告期间或对应时间点。differences 比较整个账簿与本次提交的完整证据。跨期增量导入未提交的历史凭证也会显示缺失。使用方必须保留完整原始证据并逐项复核。没有外部机构在线核验、法定会计口径或跨机事务。
