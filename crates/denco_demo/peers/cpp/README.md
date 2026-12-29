# C++ peer

denco demo 的 C++ 对端：`nlohmann/json` + `msgpack-cxx`。

本目录是**入库的独立工程**，不依赖 `scripts/gen-peers.sh`、不依赖
`denco/.tmp/interop-lab`，可直接用 CMake 或 `g++` 构建。

## 依赖

- C++20 编译器（实测 GCC 14）
- `nlohmann/json`（Debian: `nlohmann-json3-dev`）
- `msgpack-cxx`（Debian: `libmsgpack-cxx-dev`，提供 `<msgpack.hpp>`）

两者都是 header-only；本工程默认依赖系统默认 include 路径，不强制 CMake package
（部分发行版的 `msgpack-cxx` config 会 `find_dependency(Boost)`，header-only 用法
不需要 Boost，见 `CMakeLists.txt` 注释）。

## 构建

CMake：

```bash
cd denco
cmake -S crates/denco_demo/peers/cpp -B .tmp/demo-peers/cpp-build -DCMAKE_BUILD_TYPE=Release
cmake --build .tmp/demo-peers/cpp-build
```

没有 CMake 时直接用 g++：

```bash
cd crates/denco_demo/peers/cpp
g++ -std=c++20 -O2 -o peer_cpp main.cpp
```

`scripts/build-peers.sh cpp` 是同一命令的编排版本（优先 CMake，缺失时回退
`g++`），产物写到 `denco/.tmp/demo-peers/bin/peer_cpp`。

## 运行

demo 侧先 `bind`/`accept`（`run-all.sh` 会自动启动），本进程作为 client：

```bash
./peer_cpp --role client --transport uds \
  --path /tmp/denco-demo.sock \
  --case json-null \
  --evidence /tmp/denco-demo-evidence
```

或由仓库根目录一键跑：

```bash
crates/denco_demo/scripts/run-all.sh --peers cpp
```

## 四个 case

| case | 编码方式 | 判据 |
| --- | --- | --- |
| `json-null` | `nlohmann::json` object，`note` 显式 `nullptr` | SEMANTIC |
| `mp-mapname` | `MSGPACK_DEFINE_MAP`（str-key map；嵌套 `Meta` 也是 map） | SEMANTIC |
| `mp-array` | `MSGPACK_DEFINE`（按位置数组；嵌套 `Meta` 也是数组） | SEMANTIC |
| `mp-enum-h` | `msgpack::packer` 手拼 H：unit 裸名 / payload 单 entry map | SEMANTIC |

响应解码后逐字段与 canonical 语义比较；成功打印
`OK peer=cpp case=... transport=uds request_bytes=... response_bytes=... semantic=ok`，
失败打印 `FAIL peer_cpp: ...` 并退出 1。

## 整数与 JSON 策略（实测）

- `std::uint64_t` 字段由 msgpack-cxx 的 `pack_uint64` 写**最小宽度**无符号 tag
  （42/7/1/2 写 positive fixint），与 denco 编码同字节；但本工程仍只承诺 SEMANTIC
  （不把库版本的偶然一致写成契约）。
- `nlohmann::json` 的对象底层是 `std::map`，`dump()` 时 key 按字典序排列（与 denco
  声明顺序不同）；denco 的 JSON 配置是 `order:Any`，因此只承诺语义。
- JSON 只承诺语义：字段顺序、空白、转义、浮点文本都不保证字节一致。
