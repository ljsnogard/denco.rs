# Python peer

denco demo 的 Python 对端：标准库 `json` + `msgpack`。

## 依赖

- Python 3.10+
- `msgpack==1.0.3`（见 `requirements.txt`）

## 构建 / 运行

> 若环境没有 `python3-venv`，可直接使用系统 `python3`（前提是已安装
> `msgpack==1.0.3`）；`scripts/build-peers.sh` 会自动回退并写入解释器路径。

```bash
cd crates/denco_demo/peers/python
python3 -m venv --system-site-packages .venv
.venv/bin/pip install -r requirements.txt

# 作为 denco demo 的 client（demo 侧先 bind/accept）
.venv/bin/python peer.py \
  --role client --transport uds \
  --path /tmp/denco-demo.sock \
  --case json-null \
  --evidence /tmp/denco-demo-evidence
```

或由仓库根目录运行：

```bash
crates/denco_demo/scripts/run-all.sh --peers python --cases json-null,mp-mapname,mp-array,mp-enum-h
```

## 协议

- `json-null`：Python `json.dumps` 写 object，`note: None -> null`；
- `mp-mapname`：`msgpack.packb(dict)`，字段为字符串 key；
- `mp-array`：`msgpack.packb(list)`，字段顺序与 denco Array 布局一致；
- `mp-enum-h`：unit 裸 variant 名、payload 单 entry map，手写在 `peer.py` 的 `BATCH`。

响应由 `msgpack` / `json` 解码后与 canonical 语义逐字段比较；成功打印
`OK peer=python ...`，失败打印 `FAIL peer=python: ...` 并退出 1。
