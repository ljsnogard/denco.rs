// denco demo Java 协议对端（Java 21）。
//
// 实现 crates/denco_demo/docs/PEER_PROTOCOL.md 的统一 CLI。demo 侧是 server（bind +
// accept），本对端是 client（connect）：
//
//   java -cp <classes>:<deps/*> lab.peer.PeerJava \
//       --role client --transport uds --path <sock> \
//       --case json-null|mp-mapname|mp-array|mp-enum-h [--evidence <dir>]
//
// 时序：connect → 写请求 → shutdownOutput() 关闭写半部 → 读到 EOF（read 返回 -1）
// 得到响应 → 按 case 解码并与 canonical 语义逐字段比较 → 写证据 → 打印 OK。
//
// 编码策略：
//   * json-null：Jackson databind 序列化显式 @JsonProperty 的 POJO；
//   * mp-mapname：MessagePacker 手写 str-key map；
//   * mp-array：MessagePacker 手写位置数组；
//   * mp-enum-h：手写 H（unit 裸字符串，payload 单 entry map）。
//
// 解码策略：
//   * json-null：Jackson 回填 POJO；
//   * MP：MessageUnpacker.unpackValue() 的 Value 树逐字段校验（H 与 Main.java
//     的 decodeKindH 同一形状）。
//
// 整数：MSG-PACK 的 u64 只接受无符号 tag；实测 msgpack-core 0.9.12 的
// MessagePacker.packLong / packInt 对正数写 positive fixint / uint8/16/32/64，
// 因此这里统一用 packLong（42 -> 0x2a，7 -> 0x07，1 -> 0x01，2 -> 0x02）。
//
// Java 21 protocol peer of the denco demo. UDS client only; encodes with Jackson
// databind / msgpack-core and validates the decoded response field by field.

package lab.peer;

import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import org.msgpack.core.MessagePack;
import org.msgpack.core.MessagePacker;
import org.msgpack.core.MessageUnpacker;
import org.msgpack.value.Value;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.PrintStream;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SocketChannel;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;

/**
 * denco demo 的 Java 协议对端（仅 UDS client）。
 *
 * <p>四个 case（{@code json-null} / {@code mp-mapname} / {@code mp-array} /
 * {@code mp-enum-h}）共用同一条连接时序：写请求、关闭写半部、读到 EOF、校验响应。
 * 成功退出 0，运行失败退出 1，参数错误退出 2。</p>
 *
 * <p>Java protocol peer of the denco demo (UDS client only). Exit codes: 0 on
 * success, 1 on runtime failure, 2 on usage errors.</p>
 */
public final class PeerJava {
    /** 对端标识（证据文件名与 OK 行）。 */
    private static final String PEER = "java";

    /** 传输标签（本 peer 只实现 UDS）。 */
    private static final String TRANSPORT = "uds";

    /** canonical Record 的 id。 */
    private static final long RECORD_ID = 42L;

    /** canonical Record 的 name（UTF-8 中文字符串）。 */
    private static final String RECORD_NAME = "denco 互操作";

    /** canonical Record 的 score。 */
    private static final double RECORD_SCORE = 3.5;

    /** canonical Record 的 tags。 */
    private static final List<String> RECORD_TAGS = List.of("rust", "json", "msgpack");

    /** canonical Meta 的 lang。 */
    private static final String META_LANG = "zh";

    /** canonical Meta 的 weight。 */
    private static final long META_WEIGHT = 7L;

    /** canonical Batch 的 id。 */
    private static final long BATCH_ID = 42L;

    /** JSON 编解码器；保持 Jackson 默认的 FAIL_ON_UNKNOWN_PROPERTIES=true。 */
    private static final ObjectMapper MAPPER = new ObjectMapper();

    /** 所有合法 case id。 */
    private static final List<String> CASES =
            List.of("json-null", "mp-mapname", "mp-array", "mp-enum-h");

    private PeerJava() {
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // canonical 模型（字段名全部显式小写，note 显式 null）
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /** canonical 嵌套 struct：语言标识与权重。 */
    public static final class Meta {
        /** 语言标识（"zh"）。 */
        @JsonProperty("lang")
        public String lang;

        /** 权重（7）。 */
        @JsonProperty("weight")
        public long weight;
    }

    /** canonical Record（JSON 与 MP struct 共用的 7 字段模型）。 */
    public static final class Record {
        /** 记录 id。 */
        @JsonProperty("id")
        public long id;

        /** 名称。 */
        @JsonProperty("name")
        public String name;

        /** 是否激活。 */
        @JsonProperty("active")
        public boolean active;

        /** 分数。 */
        @JsonProperty("score")
        public double score;

        /** 标签列表。 */
        @JsonProperty("tags")
        public List<String> tags;

        /** 嵌套元信息。 */
        @JsonProperty("meta")
        public Meta meta;

        /** 备注；canonical 值为 null，Jackson 默认写显式 null。 */
        @JsonProperty("note")
        public String note;
    }

    /** 构造 canonical Record（与 crates/denco_demo/src/model.rs 的 record_sample_ 一致）。 */
    private static Record canonicalRecord() {
        Record record = new Record();
        record.id = RECORD_ID;
        record.name = RECORD_NAME;
        record.active = true;
        record.score = RECORD_SCORE;
        record.tags = RECORD_TAGS;
        record.meta = new Meta();
        record.meta.lang = META_LANG;
        record.meta.weight = META_WEIGHT;
        record.note = null;
        return record;
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // 主流程
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /**
     * 入口：解析参数 → 编码请求 → UDS 往返 → 校验响应 → 证据/OK 行。
     *
     * @param args 统一 CLI 参数
     */
    public static void main(String[] args) {
        if (containsHelp(args)) {
            printUsage(System.out);
            return;
        }
        int code;
        try {
            code = run(parseArgs(args));
        } catch (UsageException error) {
            System.err.println("用法错误：" + error.getMessage());
            printUsage(System.err);
            code = 2;
        } catch (Exception error) {
            String message = error.getMessage();
            if (message == null || message.isEmpty()) {
                message = error.getClass().getSimpleName();
            }
            System.err.println("FAIL peer_" + PEER + ": " + message);
            code = 1;
        }
        System.exit(code);
    }

    /** 执行一次完整的协议往返。 */
    private static int run(Options options) throws Exception {
        byte[] request = encodeRequest(options.caseId);
        byte[] response = exchange(Path.of(options.path), request);
        checkResponse(options.caseId, response);

        if (options.evidence != null) {
            Path evidence = Path.of(options.evidence);
            Files.createDirectories(evidence);
            Files.write(evidence.resolve(PEER + "-request.bin"), request);
            Files.write(evidence.resolve(PEER + "-response.bin"), response);
        }

        System.out.println("OK peer=" + PEER
                + " case=" + options.caseId
                + " transport=" + TRANSPORT
                + " request_bytes=" + request.length
                + " response_bytes=" + response.length
                + " semantic=ok expected_byte_equal=false");
        return 0;
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // CLI
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /** 解析后的命令行选项。 */
    private static final class Options {
        /** UDS 路径。 */
        private String path;

        /** case id。 */
        private String caseId;

        /** 证据目录；null 表示不写证据。 */
        private String evidence;
    }

    /** 用法错误（退出码 2）。 */
    private static final class UsageException extends Exception {
        private static final long serialVersionUID = 1L;

        private UsageException(String message) {
            super(message);
        }
    }

    /** 是否请求帮助；只做最简单的识别，帮助不参与协议往返。 */
    private static boolean containsHelp(String[] args) {
        for (String arg : args) {
            if ("--help".equals(arg) || "-h".equals(arg)) {
                return true;
            }
        }
        return false;
    }

    private static void printUsage(PrintStream out) {
        out.println("用法：java -cp <classes>:<deps/*> lab.peer.PeerJava"
                + " --role client --transport uds --path <sock>"
                + " --case json-null|mp-mapname|mp-array|mp-enum-h"
                + " [--evidence <dir>]");
    }

    /**
     * 严格解析统一 CLI：只接受 {@code --role client} 与 {@code --transport uds}。
     * 缺少参数、重复参数、未知参数或非法取值都抛 {@link UsageException}。
     */
    private static Options parseArgs(String[] args) throws UsageException {
        String role = null;
        String transport = null;
        String path = null;
        String caseId = null;
        String evidence = null;

        for (int index = 0; index < args.length; index++) {
            String flag = args[index];
            switch (flag) {
                case "--role":
                    rejectDuplicate(role, "--role");
                    role = valueOf(args, index, flag);
                    index++;
                    break;
                case "--transport":
                    rejectDuplicate(transport, "--transport");
                    transport = valueOf(args, index, flag);
                    index++;
                    break;
                case "--path":
                    rejectDuplicate(path, "--path");
                    path = valueOf(args, index, flag);
                    index++;
                    break;
                case "--case":
                    rejectDuplicate(caseId, "--case");
                    caseId = valueOf(args, index, flag);
                    index++;
                    break;
                case "--evidence":
                    rejectDuplicate(evidence, "--evidence");
                    evidence = valueOf(args, index, flag);
                    index++;
                    break;
                default:
                    throw new UsageException("未知参数：" + flag);
            }
        }

        if (!"client".equals(role)) {
            throw new UsageException("只支持 --role client（实际：" + role + "）");
        }
        if (!"uds".equals(transport)) {
            throw new UsageException("只支持 --transport uds（实际：" + transport + "）");
        }
        if (path == null || path.isEmpty()) {
            throw new UsageException("--path <sock> 必填");
        }
        if (caseId == null) {
            throw new UsageException("--case <id> 必填");
        }
        if (!CASES.contains(caseId)) {
            throw new UsageException("未知 case：" + caseId + "（可选：" + CASES + "）");
        }

        Options options = new Options();
        options.path = path;
        options.caseId = caseId;
        options.evidence = evidence;
        return options;
    }

    /** 取选项值；缺值抛用法错误。 */
    private static String valueOf(String[] args, int index, String flag)
            throws UsageException {
        if (index + 1 >= args.length) {
            throw new UsageException(flag + " 缺少取值");
        }
        return args[index + 1];
    }

    /** 拒绝重复参数。 */
    private static void rejectDuplicate(String current, String flag) throws UsageException {
        if (current != null) {
            throw new UsageException(flag + " 重复出现");
        }
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // UDS 往返
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /**
     * UDS 一次往返：connect → 写全部请求 → shutdownOutput() 关闭写半部 →
     * 循环 read 到 -1（EOF）收集响应。
     *
     * @param socketPath demo server 监听的 UDS 路径
     * @param request 请求原始字节
     * @return 响应原始字节
     */
    private static byte[] exchange(Path socketPath, byte[] request) throws IOException {
        try (SocketChannel channel = SocketChannel.open(StandardProtocolFamily.UNIX)) {
            channel.connect(UnixDomainSocketAddress.of(socketPath));

            ByteBuffer output = ByteBuffer.wrap(request);
            while (output.hasRemaining()) {
                if (channel.write(output) < 0) {
                    throw new IOException("写请求时连接提前关闭");
                }
            }
            // 关闭写半部：demo 侧读到消息结束，并在写响应后关闭连接。
            channel.shutdownOutput();

            ByteArrayOutputStream response = new ByteArrayOutputStream();
            ByteBuffer input = ByteBuffer.allocate(8192);
            while (true) {
                input.clear();
                int read = channel.read(input);
                if (read < 0) {
                    break;
                }
                if (read == 0) {
                    continue;
                }
                input.flip();
                byte[] chunk = new byte[input.remaining()];
                input.get(chunk);
                response.write(chunk);
            }
            return response.toByteArray();
        }
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // 请求编码
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /** 按 case 编码请求。 */
    private static byte[] encodeRequest(String caseId) throws IOException {
        switch (caseId) {
            case "json-null":
                return MAPPER.writeValueAsBytes(canonicalRecord());
            case "mp-mapname":
                return encodeMpMapName();
            case "mp-array":
                return encodeMpArray();
            case "mp-enum-h":
                return encodeMpEnumH();
            default:
                // parseArgs 已校验，此处仅为穷尽分支。
                throw new IllegalArgumentException("未知 case：" + caseId);
        }
    }

    /** mp-mapname：str-key map，字段顺序按声明顺序。 */
    private static byte[] encodeMpMapName() throws IOException {
        ByteArrayOutputStream output = new ByteArrayOutputStream();
        try (MessagePacker packer = MessagePack.newDefaultPacker(output)) {
            packer.packMapHeader(7);

            packer.packString("id");
            packer.packLong(RECORD_ID);

            packer.packString("name");
            packer.packString(RECORD_NAME);

            packer.packString("active");
            packer.packBoolean(true);

            packer.packString("score");
            packer.packDouble(RECORD_SCORE);

            packer.packString("tags");
            packer.packArrayHeader(RECORD_TAGS.size());
            for (String tag : RECORD_TAGS) {
                packer.packString(tag);
            }

            packer.packString("meta");
            packer.packMapHeader(2);
            packer.packString("lang");
            packer.packString(META_LANG);
            packer.packString("weight");
            packer.packLong(META_WEIGHT);

            packer.packString("note");
            packer.packNil();
        }
        return output.toByteArray();
    }

    /** mp-array：位置数组 [id,name,active,score,tags,[lang,weight],null]。 */
    private static byte[] encodeMpArray() throws IOException {
        ByteArrayOutputStream output = new ByteArrayOutputStream();
        try (MessagePacker packer = MessagePack.newDefaultPacker(output)) {
            packer.packArrayHeader(7);

            packer.packLong(RECORD_ID);
            packer.packString(RECORD_NAME);
            packer.packBoolean(true);
            packer.packDouble(RECORD_SCORE);

            packer.packArrayHeader(RECORD_TAGS.size());
            for (String tag : RECORD_TAGS) {
                packer.packString(tag);
            }

            // 嵌套 Meta 在 Array 布局下也是位置数组 [lang, weight]。
            packer.packArrayHeader(2);
            packer.packString(META_LANG);
            packer.packLong(META_WEIGHT);

            packer.packNil();
        }
        return output.toByteArray();
    }

    /**
     * mp-enum-h：Batch 是 MapName struct，kinds 是 H 形状的 enum 序列：
     * unit → 裸字符串；payload variant → 单 entry map。
     */
    private static byte[] encodeMpEnumH() throws IOException {
        ByteArrayOutputStream output = new ByteArrayOutputStream();
        try (MessagePacker packer = MessagePack.newDefaultPacker(output)) {
            packer.packMapHeader(2);

            packer.packString("id");
            packer.packLong(BATCH_ID);

            packer.packString("kinds");
            packer.packArrayHeader(4);

            // Unit
            packer.packString("Unit");

            // Num(7)
            packer.packMapHeader(1);
            packer.packString("Num");
            packer.packLong(7L);

            // Pair(1, true)
            packer.packMapHeader(1);
            packer.packString("Pair");
            packer.packArrayHeader(2);
            packer.packLong(1L);
            packer.packBoolean(true);

            // Named { id: 7, tags: [1, 2] }
            packer.packMapHeader(1);
            packer.packString("Named");
            packer.packMapHeader(2);
            packer.packString("id");
            packer.packLong(7L);
            packer.packString("tags");
            packer.packArrayHeader(2);
            packer.packLong(1L);
            packer.packLong(2L);
        }
        return output.toByteArray();
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // 响应解码与语义校验
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /** 按 case 解码响应并逐字段比较 canonical 语义。 */
    private static void checkResponse(String caseId, byte[] response) throws IOException {
        switch (caseId) {
            case "json-null":
                checkJsonResponse(response);
                return;
            case "mp-mapname": {
                Record record = decodeMapName(unpack(response));
                checkRecord(record, "mp-mapname 响应");
                return;
            }
            case "mp-array": {
                Record record = decodeArray(unpack(response));
                checkRecord(record, "mp-array 响应");
                return;
            }
            case "mp-enum-h":
                checkBatch(unpack(response));
                return;
            default:
                throw new IllegalArgumentException("未知 case：" + caseId);
        }
    }

    /**
     * json-null 响应：先确认顶层恰好 7 个 canonical 字段（含显式 note），
     * 再交给 Jackson 回填 POJO 并逐字段比较。未知字段仍由 Jackson 默认的
     * FAIL_ON_UNKNOWN_PROPERTIES=true 拒绝。
     */
    private static void checkJsonResponse(byte[] response) throws IOException {
        JsonNode root = MAPPER.readTree(response);
        require(root != null && root.isObject(), "json-null 响应：顶层应为 JSON object");

        List<String> fields = List.of(
                "id", "name", "active", "score", "tags", "meta", "note");
        require(root.size() == fields.size(),
                "json-null 响应：顶层字段数期望 " + fields.size()
                        + "，实际 " + root.size());
        for (String field : fields) {
            require(root.has(field), "json-null 响应：缺少字段 " + field);
        }

        JsonNode meta = root.get("meta");
        require(meta != null && meta.isObject(), "json-null 响应：meta 应为 object");
        require(meta.size() == 2, "json-null 响应：meta 应有 2 个字段");
        require(meta.has("lang"), "json-null 响应：meta 缺少 lang");
        require(meta.has("weight"), "json-null 响应：meta 缺少 weight");

        Record record = MAPPER.treeToValue(root, Record.class);
        checkRecord(record, "json-null 响应");
    }

    /** 逐字段校验 canonical Record。 */
    private static void checkRecord(Record record, String source) {
        require(record != null, source + "：解码结果为 null");
        require(record.id == RECORD_ID,
                source + "：id 期望 " + RECORD_ID + "，实际 " + record.id);
        require(RECORD_NAME.equals(record.name),
                source + "：name 不匹配（实际 " + record.name + "）");
        require(record.active, source + "：active 应为 true");
        require(Double.compare(record.score, RECORD_SCORE) == 0,
                source + "：score 期望 " + RECORD_SCORE + "，实际 " + record.score);
        require(RECORD_TAGS.equals(record.tags),
                source + "：tags 期望 " + RECORD_TAGS + "，实际 " + record.tags);
        require(record.meta != null, source + "：meta 缺失");
        require(META_LANG.equals(record.meta.lang),
                source + "：meta.lang 期望 " + META_LANG + "，实际 " + record.meta.lang);
        require(record.meta.weight == META_WEIGHT,
                source + "：meta.weight 期望 " + META_WEIGHT
                        + "，实际 " + record.meta.weight);
        require(record.note == null, source + "：note 应为 null，实际 " + record.note);
    }

    /** 解 MapName 布局的 Record。 */
    private static Record decodeMapName(Value root) {
        Record record = new Record();
        record.id = integer(mapGet(root, "id"));
        record.name = str(mapGet(root, "name"));
        record.active = bool(mapGet(root, "active"));
        record.score = f64(mapGet(root, "score"));
        record.tags = strings(mapGet(root, "tags"));
        Value meta = mapGet(root, "meta");
        record.meta = new Meta();
        record.meta.lang = str(mapGet(meta, "lang"));
        record.meta.weight = integer(mapGet(meta, "weight"));
        Value note = mapGet(root, "note");
        record.note = note.isNilValue() ? null : str(note);
        return record;
    }

    /** 解 Array 布局的 Record（位置数组，嵌套 Meta 也是数组）。 */
    private static Record decodeArray(Value root) {
        Record record = new Record();
        record.id = integer(arrayAt(root, 0));
        record.name = str(arrayAt(root, 1));
        record.active = bool(arrayAt(root, 2));
        record.score = f64(arrayAt(root, 3));
        record.tags = strings(arrayAt(root, 4));
        Value meta = arrayAt(root, 5);
        record.meta = new Meta();
        record.meta.lang = str(arrayAt(meta, 0));
        record.meta.weight = integer(arrayAt(meta, 1));
        Value note = arrayAt(root, 6);
        record.note = note.isNilValue() ? null : str(note);
        return record;
    }

    /** 解并校验 mp-enum-h 的 Batch：id=42 且四个 kind 形态逐个匹配。 */
    private static void checkBatch(Value root) {
        require(root.isMapValue(), "mp-enum-h 响应：Batch 应为 map");
        require(integer(mapGet(root, "id")) == BATCH_ID,
                "mp-enum-h 响应：Batch.id 期望 " + BATCH_ID);
        Value kindsValue = mapGet(root, "kinds");
        require(kindsValue.isArrayValue(), "mp-enum-h 响应：kinds 应为 array");
        List<Value> kinds = kindsValue.asArrayValue().list();
        require(kinds.size() == 4,
                "mp-enum-h 响应：kinds 长度期望 4，实际 " + kinds.size());

        // 0) Unit：裸字符串 "Unit"。
        Value unit = kinds.get(0);
        require(unit.isStringValue(), "H：Unit 应为裸字符串");
        require("Unit".equals(unit.asStringValue().asString()),
                "H：第 1 个 variant 应为 Unit");

        // 1) Num(7)
        long num = integer(payloadOf(kinds.get(1), "Num"));
        require(num == 7L, "H：Num payload 期望 7，实际 " + num);

        // 2) Pair(1, true)
        Value pair = payloadOf(kinds.get(2), "Pair");
        require(integer(arrayAt(pair, 0)) == 1L, "H：Pair.0 期望 1");
        require(bool(arrayAt(pair, 1)), "H：Pair.1 期望 true");

        // 3) Named { id: 7, tags: [1, 2] }
        Value named = payloadOf(kinds.get(3), "Named");
        require(integer(mapGet(named, "id")) == 7L, "H：Named.id 期望 7");
        Value tagsValue = mapGet(named, "tags");
        require(tagsValue.isArrayValue(), "H：Named.tags 应为 array");
        List<Value> tags = tagsValue.asArrayValue().list();
        require(tags.size() == 2, "H：Named.tags 长度期望 2，实际 " + tags.size());
        require(integer(tags.get(0)) == 1L, "H：Named.tags[0] 期望 1");
        require(integer(tags.get(1)) == 2L, "H：Named.tags[1] 期望 2");
    }

    /** 取 H 形单 entry map 的 payload，并校验 variant 名。 */
    private static Value payloadOf(Value node, String variant) {
        require(node.isMapValue(), "H：variant " + variant + " 应为 map");
        require(node.asMapValue().map().size() == 1,
                "H：variant " + variant + " 应为单 entry map");
        Map.Entry<Value, Value> entry =
                node.asMapValue().map().entrySet().iterator().next();
        require(entry.getKey().isStringValue(), "H：variant 标识应为字符串");
        String actual = entry.getKey().asStringValue().asString();
        require(variant.equals(actual),
                "H：期望 variant " + variant + "，实际 " + actual);
        return entry.getValue();
    }

    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
    // MessagePack Value 树工具
    // == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

    /** 用 MessageUnpacker 解出完整 Value 树。 */
    private static Value unpack(byte[] bytes) throws IOException {
        try (MessageUnpacker unpacker = MessagePack.newDefaultUnpacker(bytes)) {
            return unpacker.unpackValue();
        }
    }

    /** 按 str key 取 map value。 */
    private static Value mapGet(Value map, String key) {
        require(map.isMapValue(), "期望 map（key=" + key + "）");
        for (Map.Entry<Value, Value> entry : map.asMapValue().map().entrySet()) {
            if (entry.getKey().isStringValue()
                    && entry.getKey().asStringValue().asString().equals(key)) {
                return entry.getValue();
            }
        }
        throw new IllegalStateException("缺少 map key：" + key);
    }

    /** 按下标取 array 元素。 */
    private static Value arrayAt(Value array, int index) {
        require(array.isArrayValue(), "期望 array（下标 " + index + "）");
        List<Value> values = array.asArrayValue().list();
        require(index < values.size(),
                "数组下标越界：index=" + index + "，size=" + values.size());
        return values.get(index);
    }

    /** 取 string。 */
    private static String str(Value value) {
        require(value.isStringValue(), "期望 string");
        return value.asStringValue().asString();
    }

    /** 取整数（canonical 范围很小，用 long 足够）。 */
    private static long integer(Value value) {
        require(value.isIntegerValue(), "期望 integer");
        return value.asIntegerValue().asLong();
    }

    /** 取 f64。 */
    private static double f64(Value value) {
        require(value.isFloatValue(), "期望 float");
        return value.asFloatValue().toDouble();
    }

    /** 取 boolean。 */
    private static boolean bool(Value value) {
        require(value.isBooleanValue(), "期望 boolean");
        return value.asBooleanValue().getBoolean();
    }

    /** 取 string 数组。 */
    private static List<String> strings(Value value) {
        require(value.isArrayValue(), "期望 string array");
        return value.asArrayValue().list().stream().map(PeerJava::str).toList();
    }

    /** 断言；失败抛 IllegalStateException（由 main 统一转 FAIL + 退出 1）。 */
    private static void require(boolean condition, String message) {
        if (!condition) {
            throw new IllegalStateException(message);
        }
    }
}
