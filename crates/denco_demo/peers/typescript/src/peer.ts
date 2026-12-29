#!/usr/bin/env node
// denco demo 的 TypeScript/Node 对端（UDS，每连接一条消息）。
//
// 能力：
//   - JSON：原生 `JSON.stringify` / `JSON.parse`（object、显式 null）；
//   - MP struct MapName：`@msgpack/msgpack` 的 object → map 默认表示；
//   - MP struct Array：手写位置数组（`[id, name, active, score, tags, [lang,
//     weight], null]`，嵌套 struct 也是数组）；
//   - MP enum H：手写 H 形状（unit → 裸 variant 名；payload → 单 entry map）。
//
// 与 Rust 对端共用同一套 CLI 约定：
//   node dist/peer.js --role client --transport uds --path <sock> --case <id>
//                    [--evidence <dir>]
//
// 本工程入库在 `crates/denco_demo/peers/typescript/`，依赖由本目录的 `package.json` /
// `package-lock.json` 固定，不再复用 `.tmp/interop-lab/ts/node_modules`。
//
// TypeScript/Node peer of the denco demo: native JSON, `@msgpack/msgpack` for MP,
// hand-written Array and H enum representations.

import { mkdir, writeFile } from 'node:fs/promises';
import net from 'node:net';

import { decode, encode } from '@msgpack/msgpack';

const TIMEOUT_MS = 5000;

/** canonical `Record` 的语义值（与 `crates/denco_demo/src/model.rs` 一致）。 */
interface RecordValue {
    id: number;
    name: string;
    active: boolean;
    score: number;
    tags: string[];
    meta: { lang: string; weight: number };
    note: null;
}

/** 统一 CLI 的解析结果。 */
interface PeerArgs {
    role: string;
    transport: string;
    path: string;
    caseId: string;
    evidence: string;
}

function fail(message: string): never {
    process.stderr.write(`FAIL peer_ts: ${message}\n`);
    process.exit(1);
}

function require_(condition: boolean, message: string): void {
    if (!condition) {
        fail(message);
    }
}

function parseArgs(argv: string[]): PeerArgs {
    const args: PeerArgs = { role: '', transport: '', path: '', caseId: '', evidence: '' };
    for (let index = 0; index < argv.length; index += 1) {
        const flag = argv[index];
        const take = (): string => {
            require_(index + 1 < argv.length, `缺少取值：${flag}`);
            index += 1;
            return argv[index];
        };
        switch (flag) {
            case '--role':
                args.role = take();
                break;
            case '--transport':
                args.transport = take();
                break;
            case '--path':
                args.path = take();
                break;
            case '--case':
                args.caseId = take();
                break;
            case '--evidence':
                args.evidence = take();
                break;
            default:
                fail(`未知参数：${flag}`);
        }
    }
    return args;
}

function recordSample(): RecordValue {
    return {
        id: 42,
        name: 'denco 互操作',
        active: true,
        score: 3.5,
        tags: ['rust', 'json', 'msgpack'],
        meta: { lang: 'zh', weight: 7 },
        note: null,
    };
}

function checkRecord(record: unknown, source: string): void {
    require_(
        record !== null && typeof record === 'object',
        `${source}：应为 object`,
    );
    const value = record as Record<string, unknown>;
    require_(value.id === 42, `${source}：id 不匹配`);
    require_(value.name === 'denco 互操作', `${source}：name 不匹配`);
    require_(value.active === true, `${source}：active 不匹配`);
    require_(value.score === 3.5, `${source}：score 不匹配`);
    require_(
        Array.isArray(value.tags) &&
            value.tags.length === 3 &&
            value.tags[0] === 'rust' &&
            value.tags[1] === 'json' &&
            value.tags[2] === 'msgpack',
        `${source}：tags 不匹配`,
    );
    const meta = value.meta as Record<string, unknown> | null;
    require_(
        meta !== null && typeof meta === 'object' && meta.lang === 'zh' && meta.weight === 7,
        `${source}：meta 不匹配`,
    );
    require_(value.note === null, `${source}：note 应为 null/nil`);
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 请求编码 / 响应校验（按 case）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

function buildRequest(caseId: string): Buffer {
    switch (caseId) {
        case 'json-null':
            return Buffer.from(JSON.stringify(recordSample()), 'utf8');
        case 'mp-mapname':
            // @msgpack/msgpack 默认把 object 编码成 map（str key）。
            return Buffer.from(encode(recordSample()));
        case 'mp-array':
            // denco MP Array：按位置数组；嵌套 struct 也是数组。
            return Buffer.from(
                encode([
                    42,
                    'denco 互操作',
                    true,
                    3.5,
                    ['rust', 'json', 'msgpack'],
                    ['zh', 7],
                    null,
                ]),
            );
        case 'mp-enum-h':
            // denco H：unit 裸名；payload 单 entry map。
            return Buffer.from(
                encode({
                    id: 42,
                    kinds: [
                        'Unit',
                        { Num: 7 },
                        { Pair: [1, true] },
                        { Named: { id: 7, tags: [1, 2] } },
                    ],
                }),
            );
        default:
            fail(`未知 case：${caseId}`);
    }
}

function checkPayload(name: string, payload: unknown): void {
    switch (name) {
        case 'Num':
            require_(payload === 7, 'H：Num payload 应为 7');
            return;
        case 'Pair':
            require_(
                Array.isArray(payload) &&
                    payload.length === 2 &&
                    payload[0] === 1 &&
                    payload[1] === true,
                'H：Pair payload 不匹配',
            );
            return;
        case 'Named': {
            require_(
                payload !== null && typeof payload === 'object',
                'H：Named payload 不匹配',
            );
            const named = payload as Record<string, unknown>;
            require_(
                named.id === 7 &&
                    Array.isArray(named.tags) &&
                    named.tags.length === 2 &&
                    named.tags[0] === 1 &&
                    named.tags[1] === 2,
                'H：Named payload 不匹配',
            );
            return;
        }
        default:
            fail(`H：未知 variant 名 ${name}`);
    }
}

function checkH(batch: unknown): void {
    require_(
        batch !== null && typeof batch === 'object',
        'H：Batch 应为 object（map）',
    );
    const value = batch as Record<string, unknown>;
    require_(value.id === 42, 'H：Batch.id 不匹配');
    require_(Array.isArray(value.kinds), 'H：kinds 应为数组');
    const kinds = value.kinds as unknown[];
    require_(kinds.length === 4, 'H：kinds 长度应为 4');
    const [unit, num, pair, named] = kinds;
    require_(unit === 'Unit', 'H：kinds[0] 应为裸名 Unit');
    require_(
        num !== null && typeof num === 'object' && Object.keys(num as object).length === 1,
        'H：kinds[1] 应为单 entry map',
    );
    checkPayload('Num', (num as Record<string, unknown>).Num);
    require_(
        pair !== null && typeof pair === 'object' && Object.keys(pair as object).length === 1,
        'H：kinds[2] 应为单 entry map',
    );
    checkPayload('Pair', (pair as Record<string, unknown>).Pair);
    require_(
        named !== null &&
            typeof named === 'object' &&
            Object.keys(named as object).length === 1,
        'H：kinds[3] 应为单 entry map',
    );
    checkPayload('Named', (named as Record<string, unknown>).Named);
}

function verifyResponse(caseId: string, response: Buffer): void {
    switch (caseId) {
        case 'json-null': {
            let parsed: unknown;
            try {
                parsed = JSON.parse(response.toString('utf8')) as unknown;
            } catch (error) {
                fail(`JSON 解析 denco 响应失败：${(error as Error).message}`);
            }
            checkRecord(parsed, 'JSON 响应');
            return;
        }
        case 'mp-mapname': {
            let parsed: unknown;
            try {
                parsed = decode(response) as unknown;
            } catch (error) {
                fail(`MP MapName 解码 denco 响应失败：${(error as Error).message}`);
            }
            checkRecord(parsed, 'MP MapName 响应');
            return;
        }
        case 'mp-array': {
            let parsed: unknown;
            try {
                parsed = decode(response) as unknown;
            } catch (error) {
                fail(`MP Array 解码 denco 响应失败：${(error as Error).message}`);
            }
            require_(Array.isArray(parsed), 'MP Array：响应应为数组');
            const fields = parsed as unknown[];
            require_(fields.length === 7, 'MP Array：响应应为 7 元素数组');
            require_(fields[0] === 42, 'MP Array：id 不匹配');
            require_(fields[1] === 'denco 互操作', 'MP Array：name 不匹配');
            require_(fields[2] === true, 'MP Array：active 不匹配');
            require_(fields[3] === 3.5, 'MP Array：score 不匹配');
            require_(Array.isArray(fields[4]), 'MP Array：tags 应为数组');
            const tags = fields[4] as unknown[];
            require_(
                tags.length === 3 && tags[0] === 'rust' && tags[1] === 'json' && tags[2] === 'msgpack',
                'MP Array：tags 不匹配',
            );
            require_(Array.isArray(fields[5]), 'MP Array：meta 应为数组');
            const meta = fields[5] as unknown[];
            require_(
                meta.length === 2 && meta[0] === 'zh' && meta[1] === 7,
                'MP Array：meta 不匹配',
            );
            require_(fields[6] === null, 'MP Array：note 应为 nil');
            return;
        }
        case 'mp-enum-h': {
            let parsed: unknown;
            try {
                parsed = decode(response) as unknown;
            } catch (error) {
                fail(`MP enum H 解码 denco 响应失败：${(error as Error).message}`);
            }
            checkH(parsed);
            return;
        }
        default:
            fail(`未知 case：${caseId}`);
    }
}

// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====
// 传输（UDS）
// == ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ==== ====

function exchange(path: string, request: Buffer): Promise<Buffer> {
    return new Promise((resolve, reject) => {
        const socket = net.connect(path);
        const chunks: Buffer[] = [];
        let settled = false;
        const finish = (callback: (value: Buffer | Error) => void, value: Buffer | Error): void => {
            if (settled) {
                return;
            }
            settled = true;
            callback(value);
        };
        socket.setTimeout(TIMEOUT_MS);
        socket.on('connect', () => {
            socket.write(request);
            // end() 发送 FIN（关闭写半部），demo 解码完响应后由它关闭连接。
            socket.end();
        });
        socket.on('data', (chunk: Buffer) => chunks.push(chunk));
        socket.on('end', () => finish(resolve as (value: Buffer | Error) => void, Buffer.concat(chunks)));
        socket.on('error', (error: Error) => finish(reject as (value: Buffer | Error) => void, error));
        socket.on('timeout', () =>
            finish(reject as (value: Buffer | Error) => void, new Error('UDS 读写超时')),
        );
    });
}

async function writeEvidence(dir: string, name: string, bytes: Buffer): Promise<void> {
    if (!dir) {
        return;
    }
    await mkdir(dir, { recursive: true });
    await writeFile(`${dir}/${name}`, bytes);
}

async function main(): Promise<void> {
    const args = parseArgs(process.argv.slice(2));
    require_(args.role === 'client', 'TS 对端只支持 --role client（demo 是 server）');
    require_(args.transport === 'uds', 'TS 对端只支持 --transport uds');
    require_(args.path !== '', '缺少 --path <sock>');

    const request = buildRequest(args.caseId);
    const response = await exchange(args.path, request);
    verifyResponse(args.caseId, response);

    await writeEvidence(args.evidence, 'ts-request.bin', request);
    await writeEvidence(args.evidence, 'ts-response.bin', response);
    process.stdout.write(
        `OK peer=ts case=${args.caseId} transport=uds request_bytes=${request.length} ` +
            `response_bytes=${response.length} semantic=ok expected_byte_equal=false\n`,
    );
}

main().catch((error: unknown) => fail(error instanceof Error ? error.message : String(error)));
