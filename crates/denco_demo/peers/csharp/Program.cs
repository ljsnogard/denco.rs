// denco demo C# 协议对端（UDS client）。
//
// 实现 crates/denco_demo/docs/PEER_PROTOCOL.md 的统一 CLI：
//
//   dotnet PeerCsharp.dll --role client --transport uds --path <sock> \
//       --case json-null|mp-mapname|mp-array|mp-enum-h [--evidence <dir>]
//
// 与旧文件矩阵（.tmp/interop-lab/csharp/Program.cs）的区别：
//   * 本工程是协议 peer：连接 UDS → 写请求 → Shutdown(Send) → 读到 EOF → 解码响应；
//   * 只保留协议需要的四个 case，不读写 fixtures 文件；
//   * 协议里的整数一律用 ulong：denco 的 u64 解码只接受无符号 MessagePack tag
//     （positive fixint / uint8/16/32/64），有符号 tag（0xd0-0xd3、负 fixint）会被拒绝。
//
// 中文为主；English summary: C# protocol peer over UDS for the four denco demo cases.
using System.Buffers;
using System.Diagnostics.CodeAnalysis;
using System.Net.Sockets;
using System.Text.Json;
using System.Text.Json.Serialization;
using MessagePack;

const string UsageLine =
    "用法：PeerCsharp --role client --transport uds --path <sock> " +
    "--case <json-null|mp-mapname|mp-array|mp-enum-h> [--evidence <dir>]";

try
{
    return Run(args);
}
catch (UsageException error)
{
    // 参数错误：退出码 2（与 PEER_PROTOCOL.md §1 一致），不当作运行失败。
    Console.Error.WriteLine($"用法错误：{error.Message}");
    Console.Error.WriteLine(UsageLine);
    return 2;
}
catch (Exception error)
{
    // 运行失败（IO / 解码 / 语义校验）：退出码 1，格式与仓库其它 peer 对齐。
    Console.Error.WriteLine($"FAIL peer=csharp: {error.Message}");
    return 1;
}

/// <summary>执行一次完整往返，返回进程退出码。</summary>
static int Run(string[] argv)
{
    // 与 PEER_PROTOCOL.md §1 的「--help 可查看」对齐；只有单独 --help/-h 才是帮助模式。
    if (argv.Length == 1 && (argv[0] == "--help" || argv[0] == "-h"))
    {
        Console.WriteLine(UsageLine);
        return 0;
    }

    var options = ParseArgs(argv);
    var request = EncodeRequest(options.Case);
    var response = Exchange(options.Path, request);
    CheckResponse(options.Case, response);

    if (options.Evidence is not null)
    {
        WriteEvidence(options.Evidence, request, response);
    }

    // 成功只向 stdout 打印一行；证据目录与日志不得污染这一行。
    Console.WriteLine(
        $"OK peer=csharp case={CaseIdToText(options.Case)} transport=uds " +
        $"request_bytes={request.Length} response_bytes={response.Length} " +
        "semantic=ok expected_byte_equal=false");
    Console.Out.Flush();
    return 0;
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// CLI 解析（只接受 --role client / --transport uds）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>解析协议 CLI；任何非法组合都抛 <see cref="UsageException"/>（退出码 2）。</summary>
static ParsedArgs ParseArgs(string[] argv)
{
    string? role = null;
    string? transport = null;
    string? path = null;
    string? caseText = null;
    string? evidence = null;

    for (var index = 0; index < argv.Length; index++)
    {
        var argument = argv[index];

        // 取值型参数的统一读取；越界按用法错误处理。
        string TakeValue()
        {
            if (index + 1 >= argv.Length)
            {
                throw new UsageException($"参数 {argument} 缺少取值");
            }

            return argv[++index];
        }

        switch (argument)
        {
            case "--role":
                role = Once(role, argument, TakeValue());
                break;
            case "--transport":
                transport = Once(transport, argument, TakeValue());
                break;
            case "--path":
                path = Once(path, argument, TakeValue());
                break;
            case "--case":
                caseText = Once(caseText, argument, TakeValue());
                break;
            case "--evidence":
                evidence = Once(evidence, argument, TakeValue());
                break;
            default:
                throw new UsageException($"未知参数：{argument}");
        }
    }

    if (role is null)
    {
        throw new UsageException("缺少 --role（只支持 client）");
    }

    if (role != "client")
    {
        throw new UsageException($"--role 只支持 client，实际 {role}");
    }

    if (transport is null)
    {
        throw new UsageException("缺少 --transport（只支持 uds）");
    }

    if (transport != "uds")
    {
        throw new UsageException($"--transport 只支持 uds，实际 {transport}");
    }

    if (path is null)
    {
        throw new UsageException("--transport uds 时必须给 --path <sock>");
    }

    if (path.Length == 0)
    {
        throw new UsageException("--path 不能为空");
    }

    if (caseText is null)
    {
        throw new UsageException("缺少 --case");
    }

    if (evidence is not null && evidence.Length == 0)
    {
        throw new UsageException("--evidence 不能为空");
    }

    return new ParsedArgs(path, ParseCase(caseText), evidence);
}

/// <summary>同一参数出现多次视为用法错误，避免歧义。</summary>
static string Once(string? current, string name, string value)
{
    if (current is not null)
    {
        throw new UsageException($"参数 {name} 重复");
    }

    return value;
}

/// <summary>case id → 枚举。</summary>
static CaseId ParseCase(string text) => text switch
{
    "json-null" => CaseId.JsonNull,
    "mp-mapname" => CaseId.MpMapName,
    "mp-array" => CaseId.MpArray,
    "mp-enum-h" => CaseId.MpEnumH,
    _ => throw new UsageException(
        $"未知 --case：{text}（支持 json-null、mp-mapname、mp-array、mp-enum-h）"),
};

/// <summary>枚举 → 稳定的 case id（OK 行与证据目录名使用）。</summary>
static string CaseIdToText(CaseId value) => value switch
{
    CaseId.JsonNull => "json-null",
    CaseId.MpMapName => "mp-mapname",
    CaseId.MpArray => "mp-array",
    CaseId.MpEnumH => "mp-enum-h",
    _ => throw new InvalidOperationException($"未知 case 枚举值：{value}"),
};

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// UDS 往返：connect → 写请求 → 关闭写半部 → 读到 EOF
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>
/// 与 demo（server）完成一次「一方一条消息」的 UDS 往返。
/// 写完后 <c>Shutdown(Send)</c> 关闭写半部；响应以 EOF 为结束边界。
/// </summary>
static byte[] Exchange(string path, byte[] request)
{
    using var socket = new Socket(
        AddressFamily.Unix,
        SocketType.Stream,
        ProtocolType.Unspecified);
    socket.SendTimeout = 5000;
    socket.ReceiveTimeout = 5000;
    socket.Connect(new UnixDomainSocketEndPoint(path));

    // Send 可能短写；循环到全部字节写出。
    var sent = 0;
    while (sent < request.Length)
    {
        var count = socket.Send(request, sent, request.Length - sent, SocketFlags.None);
        if (count <= 0)
        {
            throw new IOException("写请求时连接提前关闭");
        }

        sent += count;
    }

    // 关闭写半部：demo 侧解码到 Success 即可开始回写；它不依赖本端 EOF。
    socket.Shutdown(SocketShutdown.Send);

    using var response = new MemoryStream();
    var buffer = new byte[8192];
    while (true)
    {
        var count = socket.Receive(buffer);
        if (count == 0)
        {
            break;
        }

        response.Write(buffer, 0, count);
    }

    return response.ToArray();
}

/// <summary>把 request/response 原始字节写入证据目录（不存在则创建）。</summary>
static void WriteEvidence(string directory, byte[] request, byte[] response)
{
    Directory.CreateDirectory(directory);
    File.WriteAllBytes(Path.Combine(directory, "csharp-request.bin"), request);
    File.WriteAllBytes(Path.Combine(directory, "csharp-response.bin"), response);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// case 分派
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>按 case 生成 C# 侧请求编码。</summary>
static byte[] EncodeRequest(CaseId value) => value switch
{
    CaseId.JsonNull => EncodeJsonRequest(),
    CaseId.MpMapName => EncodeMpMapName(),
    CaseId.MpArray => EncodeMpArray(),
    CaseId.MpEnumH => EncodeMpEnumH(),
    _ => throw new InvalidOperationException($"未知 case 枚举值：{value}"),
};

/// <summary>按 case 校验 denco 响应；失败抛异常并由顶层打印 FAIL。</summary>
static void CheckResponse(CaseId value, byte[] response)
{
    switch (value)
    {
        case CaseId.JsonNull:
            CheckJsonResponse(response);
            break;
        case CaseId.MpMapName:
            CheckMpMapName(response);
            break;
        case CaseId.MpArray:
            CheckMpArray(response);
            break;
        case CaseId.MpEnumH:
            CheckMpEnumH(response);
            break;
        default:
            throw new InvalidOperationException($"未知 case 枚举值：{value}");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// JSON（System.Text.Json，字段名显式小写）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>编码 canonical Record；note 显式为 null，顶层恰好 7 个字段。</summary>
static byte[] EncodeJsonRequest()
{
    var record = new JsonRecord
    {
        Id = Canonical.Id,
        Name = Canonical.Name,
        Active = Canonical.Active,
        Score = Canonical.Score,
        Tags = [.. Canonical.Tags],
        Meta = new JsonMeta { Lang = Canonical.Lang, Weight = Canonical.Weight },
        Note = null,
    };
    return JsonSerializer.SerializeToUtf8Bytes(record, Canonical.JsonOptions);
}

/// <summary>解码并逐字段校验 JSON 响应；同时校验顶层/嵌套字段集合。</summary>
static void CheckJsonResponse(byte[] response)
{
    using var document = JsonDocument.Parse(response);
    var root = document.RootElement;
    Require(root.ValueKind == JsonValueKind.Object, "json-null: 响应根应为 JSON object");

    var seen = new HashSet<string>(StringComparer.Ordinal);
    foreach (var property in root.EnumerateObject())
    {
        Require(seen.Add(property.Name), $"json-null: 响应出现重复字段 {property.Name}");
        Require(
            Canonical.RecordFieldSet.Contains(property.Name),
            $"json-null: 响应出现未知字段 {property.Name}");
    }

    Require(
        seen.SetEquals(Canonical.RecordFieldSet),
        "json-null: 响应顶层应恰为 id/name/active/score/tags/meta/note 七个字段");

    var meta = root.GetProperty("meta");
    Require(meta.ValueKind == JsonValueKind.Object, "json-null: meta 应为 JSON object");
    var metaSeen = new HashSet<string>(StringComparer.Ordinal);
    foreach (var property in meta.EnumerateObject())
    {
        Require(metaSeen.Add(property.Name), $"json-null: meta 出现重复字段 {property.Name}");
        Require(
            Canonical.MetaFieldSet.Contains(property.Name),
            $"json-null: meta 出现未知字段 {property.Name}");
    }

    Require(
        metaSeen.SetEquals(Canonical.MetaFieldSet),
        "json-null: meta 应恰为 lang/weight 两个字段");
    Require(
        root.GetProperty("note").ValueKind == JsonValueKind.Null,
        "json-null: note 应为 JSON null");

    var record = JsonSerializer.Deserialize<JsonRecord>(response, Canonical.JsonOptions)
        ?? throw new InvalidOperationException("json-null: 反序列化得到 null");
    Require(record.Meta is not null, "json-null: meta 不应为 null");
    CheckRecordFields(
        "json-null",
        record.Id,
        record.Name,
        record.Active,
        record.Score,
        record.Tags,
        record.Meta.Lang,
        record.Meta.Weight,
        record.Note);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP struct：MapName 布局（[Key("...")] → str-key map，嵌套 Meta 也是 map）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>用 MessagePack-CSharp 高层 API 编码 MapName 布局请求。</summary>
static byte[] EncodeMpMapName()
{
    var record = new MapRecord
    {
        Id = Canonical.Id,
        Name = Canonical.Name,
        Active = Canonical.Active,
        Score = Canonical.Score,
        Tags = [.. Canonical.Tags],
        Meta = new MapMeta { Lang = Canonical.Lang, Weight = Canonical.Weight },
        Note = null,
    };
    return MessagePackSerializer.Serialize(record, MessagePackSerializerOptions.Standard);
}

/// <summary>校验 MapName 布局响应：顶层必须是 7 字段 str-key map，再逐字段比较。</summary>
static void CheckMpMapName(byte[] response)
{
    var probe = new MessagePackReader(response);
    Require(
        probe.NextMessagePackType == MessagePackType.Map,
        "mp-mapname: 响应应为 map（MapName 布局），实际顶层不是 map");
    var mapLength = probe.ReadMapHeader();
    Require(mapLength == 7, $"mp-mapname: 响应 map 应有 7 个字段，实际 {mapLength}");

    var names = new HashSet<string>(StringComparer.Ordinal);
    for (var index = 0; index < mapLength; index++)
    {
        Require(
            probe.NextMessagePackType == MessagePackType.String,
            $"mp-mapname: 第 {index} 个 key 应为 string");
        var name = probe.ReadString()
            ?? throw new InvalidOperationException($"mp-mapname: 第 {index} 个 key 不应为 null");
        Require(names.Add(name), $"mp-mapname: 响应出现重复字段 {name}");
        Require(
            Canonical.RecordFieldSet.Contains(name),
            $"mp-mapname: 响应出现未知字段 {name}");
        SkipValue(ref probe);
    }

    Require(
        names.SetEquals(Canonical.RecordFieldSet),
        "mp-mapname: 响应字段集合应恰为 id/name/active/score/tags/meta/note");

    var reader = new MessagePackReader(response);
    var record = MessagePackSerializer.Deserialize<MapRecord>(
        ref reader,
        MessagePackSerializerOptions.Standard)
        ?? throw new InvalidOperationException("mp-mapname: 反序列化得到 null");
    Require(reader.End, "mp-mapname: 响应尾部有多余字节");
    Require(record.Meta is not null, "mp-mapname: meta 不应为 null");
    CheckRecordFields(
        "mp-mapname",
        record.Id,
        record.Name,
        record.Active,
        record.Score,
        record.Tags,
        record.Meta.Lang,
        record.Meta.Weight,
        record.Note);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP struct：Array 布局（[Key(0..6)] 位置数组，嵌套 Meta 也是数组）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>用 MessagePack-CSharp 高层 API 编码 Array 布局请求。</summary>
static byte[] EncodeMpArray()
{
    var record = new ArrayRecord
    {
        Id = Canonical.Id,
        Name = Canonical.Name,
        Active = Canonical.Active,
        Score = Canonical.Score,
        Tags = [.. Canonical.Tags],
        Meta = new ArrayMeta { Lang = Canonical.Lang, Weight = Canonical.Weight },
        Note = null,
    };
    return MessagePackSerializer.Serialize(record, MessagePackSerializerOptions.Standard);
}

/// <summary>校验 Array 布局响应：顶层必须是 7 元素 array，再逐位置比较。</summary>
static void CheckMpArray(byte[] response)
{
    var probe = new MessagePackReader(response);
    Require(
        probe.NextMessagePackType == MessagePackType.Array,
        "mp-array: 响应应为 array（Array 布局），实际顶层不是 array");
    var length = probe.ReadArrayHeader();
    Require(length == 7, $"mp-array: 响应 array 应有 7 个元素，实际 {length}");

    var reader = new MessagePackReader(response);
    var record = MessagePackSerializer.Deserialize<ArrayRecord>(
        ref reader,
        MessagePackSerializerOptions.Standard)
        ?? throw new InvalidOperationException("mp-array: 反序列化得到 null");
    Require(reader.End, "mp-array: 响应尾部有多余字节");
    Require(record.Meta is not null, "mp-array: meta 不应为 null");
    CheckRecordFields(
        "mp-array",
        record.Id,
        record.Name,
        record.Active,
        record.Score,
        record.Tags,
        record.Meta.Lang,
        record.Meta.Weight,
        record.Note);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// MP enum H：手写编码/解码（unit → 裸名；payload → 单 entry map）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>
/// 手写 H 编码：Batch 是 MapName 外层 {id, kinds}；Unit 写裸字符串 "Unit"，
/// 其余 variant 写单 entry map {"Num":7} / {"Pair":[1,true]} /
/// {"Named":{"id":7,"tags":[1,2]}}。
/// 全程用 MessagePackWriter 显式写，不依赖库的默认 enum 表示。
/// </summary>
static byte[] EncodeMpEnumH()
{
    var buffer = new ArrayBufferWriter<byte>();
    var writer = new MessagePackWriter(buffer);

    writer.WriteMapHeader(2);
    writer.Write("id");
    writer.Write(Canonical.Id);
    writer.Write("kinds");
    writer.WriteArrayHeader(4);

    // Unit：裸 variant 名，不带 payload。
    writer.Write("Unit");

    // Num(u64)：单 entry map。
    writer.WriteMapHeader(1);
    writer.Write("Num");
    writer.Write(Canonical.Num);

    // Pair(u64, bool)：tuple payload 是定长 array。
    writer.WriteMapHeader(1);
    writer.Write("Pair");
    writer.WriteArrayHeader(2);
    writer.Write(Canonical.PairA);
    writer.Write(Canonical.PairB);

    // Named { id, tags }: struct payload 是 MapName map。
    writer.WriteMapHeader(1);
    writer.Write("Named");
    writer.WriteMapHeader(2);
    writer.Write("id");
    writer.Write(Canonical.NamedId);
    writer.Write("tags");
    writer.WriteArrayHeader(Canonical.NamedTags.Length);
    foreach (var tag in Canonical.NamedTags)
    {
        writer.Write(tag);
    }

    writer.Flush();
    return buffer.WrittenSpan.ToArray();
}

/// <summary>手写 H 解码响应，并把四种 variant 逐项与 canonical 比较。</summary>
static void CheckMpEnumH(byte[] response)
{
    var reader = new MessagePackReader(response);
    var batch = ReadBatchH(ref reader);
    Require(reader.End, "mp-enum-h: 响应尾部有多余字节");
    Require(batch.Id == Canonical.Id, $"mp-enum-h: Batch.id 期望 42，实际 {batch.Id}");
    Require(batch.Kinds.Count == 4, $"mp-enum-h: kinds 应有 4 个元素，实际 {batch.Kinds.Count}");

    var kinds = batch.Kinds;
    Require(kinds[0].Tag == KindTag.Unit, "mp-enum-h: kinds[0] 应为 Unit");
    Require(
        kinds[1].Tag == KindTag.Num && kinds[1].Num == Canonical.Num,
        $"mp-enum-h: kinds[1] 应为 Num(7)，实际 {kinds[1].Describe()}");
    Require(
        kinds[2].Tag == KindTag.Pair
            && kinds[2].PairA == Canonical.PairA
            && kinds[2].PairB == Canonical.PairB,
        $"mp-enum-h: kinds[2] 应为 Pair(1,true)，实际 {kinds[2].Describe()}");
    Require(
        kinds[3].Tag == KindTag.Named
            && kinds[3].NamedId == Canonical.NamedId
            && kinds[3].NamedTags.Length == 2
            && kinds[3].NamedTags[0] == 1
            && kinds[3].NamedTags[1] == 2,
        $"mp-enum-h: kinds[3] 应为 Named{{id:7,tags:[1,2]}}，实际 {kinds[3].Describe()}");
}

/// <summary>读 Batch 的 MapName 外层（字段顺序不限，但必须恰好 id/kinds）。</summary>
static BatchValue ReadBatchH(ref MessagePackReader reader)
{
    Require(
        reader.NextMessagePackType == MessagePackType.Map,
        "mp-enum-h: Batch 应为 map（MapName 外层）");
    var count = reader.ReadMapHeader();
    Require(count == 2, $"mp-enum-h: Batch 应有 2 个字段，实际 {count}");

    ulong? id = null;
    List<KindValue>? kinds = null;
    for (var index = 0; index < count; index++)
    {
        Require(
            reader.NextMessagePackType == MessagePackType.String,
            "mp-enum-h: Batch 的 key 应为 string");
        var key = reader.ReadString();
        switch (key)
        {
            case "id":
                Require(id is null, "mp-enum-h: Batch.id 重复");
                id = reader.ReadUInt64();
                break;
            case "kinds":
                Require(kinds is null, "mp-enum-h: Batch.kinds 重复");
                kinds = ReadKindsH(ref reader);
                break;
            default:
                throw new InvalidOperationException($"mp-enum-h: Batch 出现未知字段 {key}");
        }
    }

    Require(id is not null, "mp-enum-h: Batch 缺少 id");
    Require(kinds is not null, "mp-enum-h: Batch 缺少 kinds");
    return new BatchValue { Id = id.Value, Kinds = kinds! };
}

/// <summary>读 kinds 数组（每项一个 H variant）。</summary>
static List<KindValue> ReadKindsH(ref MessagePackReader reader)
{
    Require(
        reader.NextMessagePackType == MessagePackType.Array,
        "mp-enum-h: Batch.kinds 应为 array");
    var count = reader.ReadArrayHeader();
    Require(count == 4, $"mp-enum-h: Batch.kinds 应有 4 个元素，实际 {count}");

    var kinds = new List<KindValue>(count);
    for (var index = 0; index < count; index++)
    {
        kinds.Add(ReadKindH(ref reader, index));
    }

    return kinds;
}

/// <summary>读单个 H variant：裸字符串只能是 Unit；payload 必须是单 entry map。</summary>
static KindValue ReadKindH(ref MessagePackReader reader, int index)
{
    if (reader.NextMessagePackType == MessagePackType.String)
    {
        var name = reader.ReadString();
        Require(
            name == "Unit",
            $"mp-enum-h: kinds[{index}] 的裸字符串只允许 \"Unit\"，实际 {name ?? "<null>"}");
        return new KindValue { Tag = KindTag.Unit };
    }

    Require(
        reader.NextMessagePackType == MessagePackType.Map,
        $"mp-enum-h: kinds[{index}] 应为裸字符串或单 entry map");
    var count = reader.ReadMapHeader();
    Require(count == 1, $"mp-enum-h: kinds[{index}] payload 应为单 entry map，实际 {count} 项");
    Require(
        reader.NextMessagePackType == MessagePackType.String,
        $"mp-enum-h: kinds[{index}] 的 variant 名应为 string");
    var variant = reader.ReadString();

    switch (variant)
    {
        case "Num":
            return new KindValue { Tag = KindTag.Num, Num = reader.ReadUInt64() };
        case "Pair":
            return ReadPairH(ref reader, index);
        case "Named":
            return ReadNamedH(ref reader, index);
        default:
            throw new InvalidOperationException(
                $"mp-enum-h: kinds[{index}] 出现未知 variant {variant}");
    }
}

/// <summary>读 Pair payload：定长 2 元素 array [u64, bool]。</summary>
static KindValue ReadPairH(ref MessagePackReader reader, int index)
{
    Require(
        reader.NextMessagePackType == MessagePackType.Array,
        $"mp-enum-h: kinds[{index}].Pair payload 应为 array");
    var count = reader.ReadArrayHeader();
    Require(count == 2, $"mp-enum-h: kinds[{index}].Pair payload 应为 2 元素，实际 {count}");
    var first = reader.ReadUInt64();
    Require(
        reader.NextMessagePackType == MessagePackType.Boolean,
        $"mp-enum-h: kinds[{index}].Pair 第二项应为 bool");
    var second = reader.ReadBoolean();
    return new KindValue { Tag = KindTag.Pair, PairA = first, PairB = second };
}

/// <summary>读 Named payload：MapName struct {id, tags}（字段顺序不限）。</summary>
static KindValue ReadNamedH(ref MessagePackReader reader, int index)
{
    Require(
        reader.NextMessagePackType == MessagePackType.Map,
        $"mp-enum-h: kinds[{index}].Named payload 应为 map");
    var count = reader.ReadMapHeader();
    Require(count == 2, $"mp-enum-h: kinds[{index}].Named payload 应有 2 个字段，实际 {count}");

    ulong? id = null;
    ulong[]? tags = null;
    for (var field = 0; field < count; field++)
    {
        Require(
            reader.NextMessagePackType == MessagePackType.String,
            $"mp-enum-h: kinds[{index}].Named 的 key 应为 string");
        var key = reader.ReadString();
        switch (key)
        {
            case "id":
                Require(id is null, $"mp-enum-h: kinds[{index}].Named.id 重复");
                id = reader.ReadUInt64();
                break;
            case "tags":
            {
                Require(tags is null, $"mp-enum-h: kinds[{index}].Named.tags 重复");
                Require(
                    reader.NextMessagePackType == MessagePackType.Array,
                    $"mp-enum-h: kinds[{index}].Named.tags 应为 array");
                var tagCount = reader.ReadArrayHeader();
                var values = new ulong[tagCount];
                for (var tagIndex = 0; tagIndex < tagCount; tagIndex++)
                {
                    values[tagIndex] = reader.ReadUInt64();
                }

                tags = values;
                break;
            }
            default:
                throw new InvalidOperationException(
                    $"mp-enum-h: kinds[{index}].Named 出现未知字段 {key}");
        }
    }

    Require(id is not null, $"mp-enum-h: kinds[{index}].Named 缺少 id");
    Require(tags is not null, $"mp-enum-h: kinds[{index}].Named 缺少 tags");
    return new KindValue
    {
        Tag = KindTag.Named,
        NamedId = id.Value,
        NamedTags = tags!,
    };
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 通用校验与低层跳过
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>断言；失败即运行失败（顶层统一打印 FAIL 并退出 1）。</summary>
static void Require([DoesNotReturnIf(false)] bool condition, string message)
{
    if (!condition)
    {
        throw new InvalidOperationException(message);
    }
}

/// <summary>逐字段比较 canonical Record 语义值。</summary>
static void CheckRecordFields(
    string source,
    ulong id,
    string? name,
    bool active,
    double score,
    IReadOnlyList<string>? tags,
    string? lang,
    ulong weight,
    string? note)
{
    Require(id == Canonical.Id, $"{source}: id 期望 {Canonical.Id}，实际 {id}");
    Require(
        name == Canonical.Name,
        $"{source}: name 期望 \"{Canonical.Name}\"，实际 {name ?? "<null>"}");
    Require(active == Canonical.Active, $"{source}: active 期望 {Canonical.Active}，实际 {active}");
    Require(score == Canonical.Score, $"{source}: score 期望 {Canonical.Score}，实际 {score}");
    Require(
        tags is not null
            && tags.Count == 3
            && tags[0] == "rust"
            && tags[1] == "json"
            && tags[2] == "msgpack",
        $"{source}: tags 期望 [rust, json, msgpack]，实际 {DescribeTags(tags)}");
    Require(
        lang == Canonical.Lang,
        $"{source}: meta.lang 期望 \"{Canonical.Lang}\"，实际 {lang ?? "<null>"}");
    Require(
        weight == Canonical.Weight,
        $"{source}: meta.weight 期望 {Canonical.Weight}，实际 {weight}");
    Require(note is null, $"{source}: note 期望 null，实际 \"{note}\"");
}

/// <summary>tags 的可读描述（仅用于错误信息）。</summary>
static string DescribeTags(IReadOnlyList<string>? tags)
    => tags is null ? "<null>" : "[" + string.Join(", ", tags) + "]";

/// <summary>
/// 低层跳过一个 MessagePack 值（仅用于校验 MapName 顶层 key 集合）。
/// 只覆盖 canonical 会出现的类型；整数按无符号读，遇到 signed tag 直接失败，
/// 与 denco 的 u64 解码口径一致。
/// </summary>
static void SkipValue(ref MessagePackReader reader)
{
    switch (reader.NextMessagePackType)
    {
        case MessagePackType.Nil:
            reader.ReadNil();
            break;
        case MessagePackType.Boolean:
            reader.ReadBoolean();
            break;
        case MessagePackType.Integer:
            reader.ReadUInt64();
            break;
        case MessagePackType.Float:
            reader.ReadDouble();
            break;
        case MessagePackType.String:
            reader.ReadString();
            break;
        case MessagePackType.Binary:
            reader.ReadBytes();
            break;
        case MessagePackType.Array:
        {
            var count = reader.ReadArrayHeader();
            for (var index = 0; index < count; index++)
            {
                SkipValue(ref reader);
            }

            break;
        }
        case MessagePackType.Map:
        {
            var count = reader.ReadMapHeader();
            for (var index = 0; index < count; index++)
            {
                SkipValue(ref reader);
                SkipValue(ref reader);
            }

            break;
        }
        default:
            throw new InvalidOperationException(
                $"mp-mapname: 不支持跳过的 MessagePack 类型 {reader.NextMessagePackType}");
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// canonical 常量
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>
/// canonical 语义值（与 crates/denco_demo/src/model.rs 完全一致）。
/// 协议字段全部是 ulong；JSON 序列化也不会产生负整数。
/// </summary>
static class Canonical
{
    public const ulong Id = 42;
    public const string Name = "denco 互操作";
    public const bool Active = true;
    public const double Score = 3.5;
    public static readonly string[] Tags = ["rust", "json", "msgpack"];
    public const string Lang = "zh";
    public const ulong Weight = 7;

    // mp-enum-h 的四个 variant 载荷。
    public const ulong Num = 7;
    public const ulong PairA = 1;
    public const bool PairB = true;
    public const ulong NamedId = 7;
    public static readonly ulong[] NamedTags = [1, 2];

    /// <summary>JSON 顶层字段名（恰好 7 个）。</summary>
    public static readonly string[] RecordFields =
        ["id", "name", "active", "score", "tags", "meta", "note"];

    /// <summary>meta 字段名（恰好 2 个）。</summary>
    public static readonly string[] MetaFields = ["lang", "weight"];

    public static readonly HashSet<string> RecordFieldSet =
        new(RecordFields, StringComparer.Ordinal);
    public static readonly HashSet<string> MetaFieldSet =
        new(MetaFields, StringComparer.Ordinal);

    /// <summary>
    /// JSON 选项：字段名大小写敏感（配合显式 [JsonPropertyName] 全小写）；
    /// 默认包含 null 字段，因此 note 会写成 JSON null。
    /// </summary>
    public static readonly JsonSerializerOptions JsonOptions = new()
    {
        PropertyNameCaseInsensitive = false,
        WriteIndented = false,
    };
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 类型定义
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

/// <summary>CLI 用法错误（退出码 2）。</summary>
sealed class UsageException : Exception
{
    public UsageException(string message)
        : base(message)
    {
    }
}

/// <summary>四个 case id。</summary>
enum CaseId
{
    JsonNull,
    MpMapName,
    MpArray,
    MpEnumH,
}

/// <summary>解析后的 CLI 参数。</summary>
sealed class ParsedArgs
{
    public ParsedArgs(string path, CaseId @case, string? evidence)
    {
        Path = path;
        Case = @case;
        Evidence = evidence;
    }

    public string Path { get; }

    public CaseId Case { get; }

    public string? Evidence { get; }
}

/// <summary>JSON Record：字段名显式小写；note 是 string?（null → JSON null）。</summary>
sealed class JsonRecord
{
    [JsonPropertyName("id")]
    public ulong Id { get; set; }

    [JsonPropertyName("name")]
    public string Name { get; set; } = "";

    [JsonPropertyName("active")]
    public bool Active { get; set; }

    [JsonPropertyName("score")]
    public double Score { get; set; }

    [JsonPropertyName("tags")]
    public List<string> Tags { get; set; } = [];

    [JsonPropertyName("meta")]
    public JsonMeta Meta { get; set; } = new();

    [JsonPropertyName("note")]
    public string? Note { get; set; }
}

/// <summary>JSON 嵌套 Meta。</summary>
sealed class JsonMeta
{
    [JsonPropertyName("lang")]
    public string Lang { get; set; } = "";

    [JsonPropertyName("weight")]
    public ulong Weight { get; set; }
}

/// <summary>MP MapName 的嵌套 Meta（[Key("...")] → map）。</summary>
[MessagePackObject]
public sealed class MapMeta
{
    [Key("lang")]
    public string Lang { get; set; } = "";

    [Key("weight")]
    public ulong Weight { get; set; }
}

/// <summary>MP MapName 布局 Record（[Key("...")] → str-key map）。</summary>
[MessagePackObject]
public sealed class MapRecord
{
    [Key("id")]
    public ulong Id { get; set; }

    [Key("name")]
    public string Name { get; set; } = "";

    [Key("active")]
    public bool Active { get; set; }

    [Key("score")]
    public double Score { get; set; }

    [Key("tags")]
    public List<string> Tags { get; set; } = [];

    [Key("meta")]
    public MapMeta Meta { get; set; } = new();

    [Key("note")]
    public string? Note { get; set; }
}

/// <summary>MP Array 的嵌套 Meta（[Key(0..1)] → 位置数组）。</summary>
[MessagePackObject]
public sealed class ArrayMeta
{
    [Key(0)]
    public string Lang { get; set; } = "";

    [Key(1)]
    public ulong Weight { get; set; }
}

/// <summary>MP Array 布局 Record（[Key(0..6)] → 位置数组）。</summary>
[MessagePackObject]
public sealed class ArrayRecord
{
    [Key(0)]
    public ulong Id { get; set; }

    [Key(1)]
    public string Name { get; set; } = "";

    [Key(2)]
    public bool Active { get; set; }

    [Key(3)]
    public double Score { get; set; }

    [Key(4)]
    public List<string> Tags { get; set; } = [];

    [Key(5)]
    public ArrayMeta Meta { get; set; } = new();

    [Key(6)]
    public string? Note { get; set; }
}

/// <summary>enum H 的 variant 标识（仅用于本端语义比较，不上 wire）。</summary>
enum KindTag
{
    Unit,
    Num,
    Pair,
    Named,
}

/// <summary>解出的 enum 语义值：一个类型承载四种形态。</summary>
sealed class KindValue
{
    public KindTag Tag { get; init; }

    public ulong Num { get; init; }

    public ulong PairA { get; init; }

    public bool PairB { get; init; }

    public ulong NamedId { get; init; }

    public ulong[] NamedTags { get; init; } = [];

    /// <summary>错误信息用的可读描述。</summary>
    public string Describe() => Tag switch
    {
        KindTag.Unit => "Unit",
        KindTag.Num => $"Num({Num})",
        KindTag.Pair => $"Pair({PairA},{PairB})",
        KindTag.Named => $"Named{{id:{NamedId},tags:[{string.Join(", ", NamedTags)}]}}",
        _ => $"未知({Tag})",
    };
}

/// <summary>解出的 Batch：MapName 外层 {id, kinds}。</summary>
sealed class BatchValue
{
    public ulong Id { get; init; }

    public List<KindValue> Kinds { get; init; } = [];
}
