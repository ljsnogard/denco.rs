# TypeScript peer

denco demo 的 TypeScript/Node 对端：Node 原生 `JSON` + `@msgpack/msgpack`。

本目录是**入库的独立工程**，不依赖 `scripts/gen-peers.sh`、不依赖
`denco/.tmp/interop-lab/ts/node_modules`；依赖由本目录 `package.json` /
`package-lock.json` 固定。

## 依赖

- Node.js 20+（实测 v24）
- `@msgpack/msgpack` 3.1.3
- 构建期：`typescript` 7.0.2、`@types/node` 24.19.4

## 构建

```bash
cd crates/denco_demo/peers/typescript
npm ci
npm run build          # tsc -p tsconfig.json -> dist/peer.js
```

`scripts/build-peers.sh ts` 是同一命令的编排版本，`node_modules/` 与 `dist/`
都在本目录（被 `.gitignore` 忽略，不提交）。

## 运行

demo 侧先 `bind`/`accept`（`run-all.sh` 会自动启动），本进程作为 client：

```bash
node crates/denco_demo/peers/typescript/dist/peer.js \
  --role client --transport uds \
  --path /tmp/denco-demo.sock \
  --case json-null \
  --evidence /tmp/denco-demo-evidence
```

或由仓库根目录一键跑：

```bash
crates/denco_demo/scripts/run-all.sh --peers ts
```

## 四个 case

| case | 编码方式 | 判据 |
| --- | --- | --- |
| `json-null` | `JSON.stringify` object，`note: null` | SEMANTIC |
| `mp-mapname` | `encode(object)` → str-key map（`@msgpack/msgpack` 默认） | SEMANTIC |
| `mp-array` | 手写位置数组 `[id,name,active,score,tags,[lang,weight],null]` | SEMANTIC |
| `mp-enum-h` | 手写 H：unit 裸名 / payload 单 entry map | SEMANTIC |

响应解码后逐字段与 canonical 语义比较；成功打印
`OK peer=ts case=... transport=uds request_bytes=... response_bytes=... semantic=ok`，
失败打印 `FAIL peer_ts: ...` 并退出 1。

## 整数策略（实测）

- JS `number` 是 IEEE754 double：本 demo 只演示 `<= 2^53 - 1` 的安全整数
  （canonical 值 42/7/1/2）。更大的 `u64` 需要 `BigInt`，不在本 demo 承诺范围
  （见 [`docs/MATRIX.md`](../../docs/MATRIX.md) §4 #7）。
- `@msgpack/msgpack` 对正安全整数写**最小宽度**无符号 tag（42/7/1/2 为 positive
  fixint），实测请求/响应字节与 denco 一致；但本工程只承诺 SEMANTIC。
- JSON 只承诺语义：字段顺序、空白、转义、浮点文本都不保证字节一致。
- 只支持 UDS client；不支持 `stdio`/多消息/Windows 命名管道。
