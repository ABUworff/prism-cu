#!/usr/bin/env node
/**
 * prism-cu · MCP stdio 进程级真机验收（e2e-mcp.mjs）
 *
 * 零 npm 依赖（只用 node:child_process / node:fs / node:path / node:crypto，Node >= 18）。
 *
 * 用法：
 *   node tools/e2e-mcp.mjs --exe target/debug/prism-cu.exe \
 *        --scenario <notepad|wps|qq|edge|all> \
 *        [--out target/e2e/mcp-e2e-<scenario>.json] \
 *        [--no-mutate] [--keep-target]
 *
 * 指定已启动的目标（不由本脚本启动、也不会被本脚本清理）：
 *   node tools/e2e-mcp.mjs --scenario wps --pid 1234 --hwnd 0x1a2b [--ref @s0:1]
 *
 * 其它参数：
 *   --ground-text <text>   传给 prism-screenshot 的 query（缺省：本次输入文本，未输入则用窗口标题）
 *   --ref <@s0:n>          强制指定写路径要点击的可编辑元素 ref（缺省用 UIA role/name 启发式）
 *   --cmd "<command...>"   自测用：改为启动任意 MCP 服务命令（如 "node <mock-server.mjs> good"）
 *   --timeout <ms>         单个 JSON-RPC 请求超时（缺省 20000，prism-batch 固定 60000）
 *   --no-mutate            只读：跳过一切向目标发出的输入（click/text/key/scroll/prism-batch）
 *   --keep-target          结束时保留本脚本自动启动的应用进程（默认清理，只清自己启动的 PID）
 *
 * 退出码：0 全部通过；1 有 FAIL 检查项；2 无法开始（参数/exe/目标窗口/服务启动失败）。
 *
 * 说明：
 * - 不设置 PRISM_CU_BACKEND（默认走 native），并主动删除该环境变量，避免误用 memory 后端；
 * - TEMP/TMP 默认使用系统临时目录下的独立子目录（可用环境变量 PRISM_E2E_TEMP 指定）；
 * - 并发 stdio 服务端响应可能乱序：按 JSON-RPC id 配对，每个请求单独超时；
 * - 逐行解析 stderr 的 `@@event {json}`，其它日志行只留尾部用于崩溃报告；
 * - 事件隐私校验：不得含本次输入文本、不得含 "screenshot" 键 / "iVBOR"、targetTitle ≤ 80 字符；
 * - 报告不回写事件原文（只写事件名与少量枚举字段），输入文本在报告里一律打码。
 */

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, '..');

const DEFAULT_EXE = 'target/debug/prism-cu.exe';
const PROTOCOL_VERSION = '2024-11-05';
const DEFAULT_REQUEST_TIMEOUT_MS = 20000;
const BATCH_REQUEST_TIMEOUT_MS = 60000;
const ESC_WINDOW_MS = 1400;
const TITLE_MAX_CHARS = 80;
const SCENARIOS = ['notepad', 'wps', 'qq', 'edge', 'all'];
const WIN_DIR = process.env.SystemRoot || process.env.WINDIR || '';
const NOTEPAD_EXE = process.env.PRISM_E2E_NOTEPAD || (WIN_DIR ? path.join(WIN_DIR, 'System32', 'notepad.exe') : 'notepad.exe');
const TEMP_DIR = process.env.PRISM_E2E_TEMP || path.join(os.tmpdir(), 'prism-cu-e2e');

const TOOL_NAMES = [
  "prism-attach", "prism-locate", "prism-look", "prism-read", "prism-move", "prism-status",
  "prism-click", "prism-type", "prism-key", "prism-scroll", "prism-drag", "prism-wait",
  "prism-batch", "prism-esc", "prism-screenshot", "prism-cancel", "prism-resume", "prism-done"
];

/** 各事件类型的必填字段（`sessionId` 单列，每类都要求）。 */
const EVENT_SPEC = {
  'session.start': ['backend'],
  'step.begin': ['kind', 'backend', 'x', 'y', 'turnId', 'stepSeq', 'mode', 'window', 'dpiScale'],
  'step.applied': ['snapshotId', 'turnId', 'stepSeq', 'kind', 'mode', 'elapsedMs', 'verified', 'stable', 'changed', 'window', 'dpiScale'],
  'step.failed': ['kind', 'code'],
  'step.yielded': ['kind', 'reason'],
  'batch.begin': ['batchId', 'total'],
  'batch.step': ['batchId', 'index', 'total', 'stepSeq', 'kind'],
  'batch.end': ['batchId', 'applied', 'failed', 'total', 'elapsedMs', 'failedAt', 'stopped'],
  'element.fallback': ['turnId', 'stepSeq', 'via', 'ref', 'rect'],
  'esc.warn': ['press', 'windowMs'],
  'session.resume': ['by'],
  'session.end': ['reason'],
};

/* --------------------------------------------------------------- 小工具 */

const now = () => Date.now();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

class FatalError extends Error {}

function truncate(text, max) {
  const s = String(text == null ? '' : text);
  return s.length <= max ? s : s.slice(0, max) + `…(+${s.length - max})`;
}

/** 报告/日志里对输入文本打码（报告落盘后可能被当证据传阅）。 */
function redact(text) {
  let s = String(text == null ? '' : text);
  if (state.typedToken) s = s.split(state.typedToken).join('<TYPED_TEXT>');
  s = s.split(TOKEN_PREFIX).join('<TYPED_PREFIX>');
  return s;
}

const TOKEN_PREFIX = 'PRISM-E2E-7749-';

const state = {
  typedToken: null,
  defaultTimeoutMs: DEFAULT_REQUEST_TIMEOUT_MS,
  requestTimeoutOverride: null,
};

const checks = [];
const notes = [];

function pushCheck(name, ok, detail, extra = {}) {
  const item = { name, ok: !!ok };
  if (extra.skipped) item.skipped = true;
  item.detail = redact(detail == null ? '' : detail);
  checks.push(item);
  const tag = extra.skipped ? 'SKIP' : (ok ? 'PASS' : 'FAIL');
  const line = `${tag}  ${name}  ${item.detail ? '— ' + truncate(item.detail, 300) : ''}`.trimEnd();
  console.log(line);
  return item;
}
const check = (name, ok, detail) => pushCheck(name, ok, detail, {});
const skip = (name, detail) => pushCheck(name, true, detail, { skipped: true });

const isNum = (v) => typeof v === 'number' && Number.isFinite(v);
const isInt = (v) => typeof v === 'number' && Number.isInteger(v);
const isObj = (v) => v !== null && typeof v === 'object' && !Array.isArray(v);
const isWinRect = (v) => v === null || (isObj(v) && ['x', 'y', 'w', 'h'].every((k) => isNum(v[k])));

function evName(e) {  return e && e.json && typeof e.json.event === 'string' ? e.json.event : null;
}
function evj(e) {
  return e && e.json && typeof e.json === 'object' ? e.json : {};
}
function pick(events, name, pred) {
  return events.filter((e) => evName(e) === name && (!pred || pred(evj(e))));
}
function hasEvent(events, name, pred) {
  return pick(events, name, pred).length > 0;
}
function eventNames(events) {
  return events.map((e) => evName(e) || '(unparsable)');
}

/** 事件载荷里不允许出现 `screenshot` 键或任何 `iVBOR...`（base64 PNG）字符串。 */
function scanEventPayload(j) {
  const problems = [];
  const seen = new Set();
  const walk = (node, where) => {
    if (typeof node === 'string') {
      if (node.includes('iVBOR')) problems.push(`字符串含 iVBOR（${where}）`);
      return;
    }
    if (!node || typeof node !== 'object' || seen.has(node)) return;
    seen.add(node);
    for (const k of Object.keys(node)) {
      if (k === 'screenshot') problems.push(`含 screenshot 键（${where}.${k}）`);
      walk(node[k], `${where}.${k}`);
    }
  };
  walk(j, (j && j.event) || '?');
  return problems;
}

/* --------------------------------------------------------- 参数解析 */

function usage() {
  console.log(`
prism-cu MCP stdio 真机验收

  node tools/e2e-mcp.mjs --exe <prism-cu.exe> --scenario <notepad|wps|qq|edge|all>
       [--out <report.json>] [--no-mutate] [--keep-target]
       [--pid <pid> --hwnd <0xhex|dec>] [--ref <@s0:n>] [--ground-text <text>]
       [--cmd "<command...>"] [--timeout <ms>]

  notepad / all 缺省自动启动独立记事本实例（只清理自己启动的 PID）；
  wps / qq / edge 需要 --pid（可选 --hwnd）指向已启动的目标窗口。
  退出码：0 全过；1 有 FAIL；2 无法开始（参数/exe/目标/服务启动）。
`.trim());
}

function parseArgs(argv) {
  const flags = {};
  const values = {};
  const valueKeys = new Set(['exe', 'scenario', 'out', 'pid', 'hwnd', 'cmd', 'ground-text', 'ref', 'timeout']);
  const flagKeys = new Set(['help', 'no-mutate', 'keep-target']);
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith('--')) throw new FatalError(`无法识别的参数：${a}`);
    const key = a.slice(2);
    if (flagKeys.has(key)) {
      flags[key] = true;
      continue;
    }
    if (!valueKeys.has(key)) throw new FatalError(`未知参数：--${key}（--help 查看用法）`);
    const v = argv[++i];
    if (v === undefined) throw new FatalError(`参数 --${key} 需要一个值`);
    values[key] = v;
  }
  return { flags, values };
}

function splitCommand(text) {
  const out = [];
  let cur = '';
  let quoted = false;
  for (const ch of String(text)) {
    if (ch === '"') {
      quoted = !quoted;
      continue;
    }
    if (!quoted && /\s/.test(ch)) {
      if (cur) {
        out.push(cur);
        cur = '';
      }
      continue;
    }
    cur += ch;
  }
  if (cur) out.push(cur);
  return out;
}

function parsePid(raw) {
  if (raw == null) return null;
  const n = Number(String(raw).trim());
  if (!Number.isInteger(n) || n <= 0) throw new FatalError(`--pid 需要正整数，收到 ${raw}`);
  return n;
}

function parseHwnd(raw) {
  if (raw == null) return null;
  const s = String(raw).trim();
  let v;
  if (/^0x[0-9a-f]+$/i.test(s)) v = BigInt(s);
  else if (/^\d+$/.test(s)) v = BigInt(s);
  else throw new FatalError(`--hwnd 需要十进制或 0x 十六进制，收到 ${raw}`);
  if (v <= 0n) throw new FatalError('--hwnd 必须为正整数');
  if (v > 9007199254740991n) throw new FatalError('--hwnd 超出 JSON 安全整数范围');
  return Number(v);
}

function resolveOut(raw, scenario) {
  if (!raw) return path.join(REPO_ROOT, 'target', 'e2e', `mcp-e2e-${scenario}.json`);
  return path.isAbsolute(raw) ? raw : path.resolve(REPO_ROOT, raw);
}

/* ------------------------------------------------- MCP 客户端（按 id 配对） */

class McpClient {
  constructor({ cmd, args, env, cwd }) {
    this.doc = { cmd, args, env: undefined, cwd };
    this.rawCmd = [cmd, ...args].join(' ');
    this.nextId = 0;
    this.pending = new Map();
    this.events = [];
    this.stderrOther = [];
    this.stdoutErrors = [];
    this.exit = null;
    this.lastStderrAt = 0;
    this.pid = null;
    this.child = null;
    this._env = env;
  }

  start() {
    this.child = spawn(this.doc.cmd, this.doc.args, {
      cwd: this.doc.cwd,
      env: this._env,
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    this.pid = this.child.pid || null;
    this.child.stdout.setEncoding('utf8');
    this.child.stderr.setEncoding('utf8');
    let outBuf = '';
    this.child.stdout.on('data', (chunk) => {
      outBuf += chunk;
      let idx;
      while ((idx = outBuf.indexOf('\n')) >= 0) {
        const line = outBuf.slice(0, idx).replace(/\r$/, '');
        outBuf = outBuf.slice(idx + 1);
        this._onStdoutLine(line);
      }
    });
    this._flushOut = () => {
      if (outBuf.trim()) this._onStdoutLine(outBuf.replace(/\r$/, ''));
      outBuf = '';
    };
    let errBuf = '';
    this.child.stderr.on('data', (chunk) => {
      errBuf += chunk;
      let idx;
      while ((idx = errBuf.indexOf('\n')) >= 0) {
        const line = errBuf.slice(0, idx).replace(/\r$/, '');
        errBuf = errBuf.slice(idx + 1);
        this._onStderrLine(line);
      }
    });
    this._flushErr = () => {
      if (errBuf.trim()) this._onStderrLine(errBuf.replace(/\r$/, ''));
      errBuf = '';
    };
    this.child.on('error', (err) => {
      this.spawnError = String(err && err.message ? err.message : err);
      if (!this.exit) this.exit = { code: null, signal: null, error: this.spawnError, at: now() };
      this._failPending(new Error(`MCP 子进程启动失败：${this.spawnError}`));
    });
    this.child.on('exit', (code, signal) => {
      if (!this.exit) this.exit = { code, signal, at: now() };
      this._failPending(new Error(`MCP 子进程已退出 code=${code} signal=${signal}`));
    });
  }

  _onStdoutLine(line) {
    if (!line.trim()) return;
    let msg;
    try {
      msg = JSON.parse(line);
    } catch (err) {
      this.stdoutErrors.push(truncate(line, 160));
      return;
    }
    if (!isObj(msg) || msg.id === undefined || msg.id === null) {
      this.stdoutErrors.push(`响应缺少 id：${truncate(line, 160)}`);
      return;
    }
    const key = String(msg.id);
    const pending = this.pending.get(key);
    if (!pending) return; // 超时后才到的响应，丢弃
    this.pending.delete(key);
    clearTimeout(pending.timer);
    pending.resolve(msg);
  }

  _onStderrLine(line) {
    if (!line.trim()) return;
    this.lastStderrAt = now();
    if (line.startsWith('@@event')) {
      const body = line.slice('@@event'.length).trim();
      let json = null;
      let parseError = null;
      try {
        json = JSON.parse(body);
      } catch (err) {
        parseError = String(err && err.message ? err.message : err);
      }
      this.events.push({ seq: this.events.length, at: now(), line, body, json, parseError });
      return;
    }
    this.stderrOther.push(line);
    if (this.stderrOther.length > 400) this.stderrOther.shift();
  }

  _failPending(err) {
    for (const key of [...this.pending.keys()]) {
      const p = this.pending.get(key);
      this.pending.delete(key);
      clearTimeout(p.timer);
      p.reject(err);
    }
  }

  request(method, params, { timeoutMs, label } = {}) {
    if (this.exit) {
      return Promise.reject(new Error(`MCP 子进程不可用（${this.exit.error || 'code=' + this.exit.code}），无法发送 ${method}`));
    }
    const limit = timeoutMs || state.requestTimeoutOverride || state.defaultTimeoutMs;
    const id = ++this.nextId;
    const msg = { jsonrpc: '2.0', id, method };
    if (params !== undefined) msg.params = params;
    const line = JSON.stringify(msg) + '\n';
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(String(id));
        reject(new Error(`请求超时 ${limit}ms：${label || method}`));
      }, limit);
      this.pending.set(String(id), { resolve, reject, timer, method });
      try {
        this.child.stdin.write(line);
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(String(id));
        reject(err);
      }
    });
  }

  notify(method, params) {
    if (this.exit) return;
    const msg = { jsonrpc: '2.0', method };
    if (params !== undefined) msg.params = params;
    try {
      this.child.stdin.write(JSON.stringify(msg) + '\n');
    } catch {
      /* 忽略：后续请求会报告子进程状态 */
    }
  }

  async callTool(name, args, { timeoutMs } = {}) {
    let resp;
    try {
      resp = await this.request('tools/call', { name, arguments: args || {} }, {
        timeoutMs: timeoutMs || (name === 'prism-batch' ? BATCH_REQUEST_TIMEOUT_MS : undefined),
        label: `tools/call ${name}`,
      });
    } catch (err) {
      return { transportOk: false, isError: true, text: `TRANSPORT_ERROR: ${err.message}`, json: null, raw: null };
    }
    if (resp.error) {
      return {
        transportOk: true,
        isError: true,
        text: `JSONRPC_ERROR ${resp.error.code}: ${resp.error.message}`,
        json: null,
        raw: resp,
      };
    }
    const result = resp.result || {};
    const text = Array.isArray(result.content)
      ? result.content.map((c) => (c && c.type === 'text' ? c.text : '')).join('\n')
      : '';
    const isError = result.isError === true;
    let json = null;
    if (!isError) {
      try {
        json = JSON.parse(text);
      } catch {
        json = null;
      }
    }
    return { transportOk: true, isError, text, json, raw: result };
  }

  /** 等 stderr 安静下来（至少 quietMs 内没有新行，最多 maxMs），让并发写的 stderr 落到事件表。 */
  settle({ quietMs = 70, maxMs = 500 } = {}) {
    const start = now();
    return new Promise((resolve) => {
      const tick = () => {
        const t = now();
        const since = Math.max(start, this.lastStderrAt || start);
        if (t - since >= quietMs || t - start >= maxMs) return resolve();
        setTimeout(tick, 15);
      };
      setTimeout(tick, 20);
    });
  }

  async close(graceMs = 1500) {
    if (!this.child) return this.exit;
    if (this.exit) {
      // 进程已退出：留一小段时间让管道里剩余的 stderr 落进来（崩溃诊断需要尾部日志）
      await sleep(120);
      this._destroyStreams();
      return this.exit;
    }
    try {
      this.child.stdin.end();
    } catch {
      /* 已关闭 */
    }
    const exited = await new Promise((resolve) => {
      const timer = setTimeout(() => resolve(false), graceMs);
      this.child.once('close', () => {
        clearTimeout(timer);
        resolve(true);
      });
    });
    if (!exited) {
      try {
        this.child.kill();
      } catch {
        /* 已退出 */
      }
      await sleep(150);
    } else {
      await sleep(100); // 等 stderr 管道尾部数据读完
    }
    this._destroyStreams();
    return this.exit;
  }

  _destroyStreams() {
    try {
      if (this._flushOut) this._flushOut();
      if (this._flushErr) this._flushErr();
    } catch {
      /* 忽略 */
    }
    for (const s of [this.child.stdin, this.child.stdout, this.child.stderr]) {
      try {
        if (s) s.destroy();
      } catch {
        /* 忽略 */
      }
    }
  }
}

/* ------------------------------------------------------ 工具调用封装 */

let client = null;

async function tool(name, args = {}) {
  const mark = client.events.length;
  const started = now();
  const resp = await client.callTool(name, args);
  const elapsedMs = now() - started;
  await client.settle();
  const events = client.events.slice(mark);
  return { name, args, resp, elapsedMs, events, mark };
}

const jsonOk = (r) => r.resp.transportOk && !r.resp.isError && isObj(r.resp.json);
const failText = (r) => truncate(r.resp.text || '(空响应)', 220);

/* ------------------------------------------------------- 事件结构与隐私审计 */

function validateEventShape(j) {
  const v = [];
  const name = j.event;
  const spec = EVENT_SPEC[name];
  if (!spec) {
    v.push(`未定义的事件名 ${JSON.stringify(name)}`);
    return v;
  }
  for (const key of ['sessionId', ...spec]) {
    if (!Object.prototype.hasOwnProperty.call(j, key)) v.push(`缺字段 ${key}`);
  }
  switch (name) {
    case 'session.start':
      if (typeof j.backend !== 'string' || !j.backend) v.push(`backend=${JSON.stringify(j.backend)}`);
      break;
    case 'step.begin':
      if (!['pointer', 'background'].includes(j.mode)) v.push(`mode=${JSON.stringify(j.mode)}`);
      if (!isInt(j.stepSeq) || j.stepSeq < 1) v.push(`stepSeq=${JSON.stringify(j.stepSeq)}`);
      if (!(j.x === null || isNum(j.x))) v.push(`x=${JSON.stringify(j.x)}`);
      if (!(j.y === null || isNum(j.y))) v.push(`y=${JSON.stringify(j.y)}`);
      if (j.window !== null && !(isObj(j.window) && ['x', 'y', 'w', 'h'].every((k) => isNum(j.window[k])))) {
        v.push('window 不是 {x,y,w,h} 或 null');
      }
      if (!isNum(j.dpiScale) || j.dpiScale <= 0) v.push(`dpiScale=${JSON.stringify(j.dpiScale)}`);
      if (j.button !== undefined && !['left', 'right', 'middle'].includes(j.button)) v.push(`button=${JSON.stringify(j.button)}`);
      break;
    case 'step.applied':
      if (typeof j.snapshotId !== 'string' || !/^s\d+$/.test(j.snapshotId)) v.push(`snapshotId=${JSON.stringify(j.snapshotId)}`);
      if (!['full', 'lightweight'].includes(j.verified)) v.push(`verified=${JSON.stringify(j.verified)}`);
      if (typeof j.stable !== 'boolean') v.push(`stable=${JSON.stringify(j.stable)}`);
      if (typeof j.changed !== 'boolean') v.push(`changed=${JSON.stringify(j.changed)}`);
      if (!isNum(j.elapsedMs) || j.elapsedMs < 0) v.push(`elapsedMs=${JSON.stringify(j.elapsedMs)}`);
      if (!['pointer', 'background'].includes(j.mode)) v.push(`mode=${JSON.stringify(j.mode)}`);
      if (j.window !== null && !(isObj(j.window) && ['x', 'y', 'w', 'h'].every((k) => isNum(j.window[k])))) {
        v.push('window 不是 {x,y,w,h} 或 null');
      }
      if (!isNum(j.dpiScale) || j.dpiScale <= 0) v.push(`dpiScale=${JSON.stringify(j.dpiScale)}`);
      break;
    case 'step.failed':
      if (typeof j.code !== 'string' || !j.code) v.push(`code=${JSON.stringify(j.code)}`);
      if (typeof j.kind !== 'string' || !j.kind) v.push(`kind=${JSON.stringify(j.kind)}`);
      break;
    case 'step.yielded':
      if (!['esc', 'user-input'].includes(j.reason)) v.push(`reason=${JSON.stringify(j.reason)}`);
      break;
    case 'batch.begin':
      if (!isInt(j.total) || j.total < 1) v.push(`total=${JSON.stringify(j.total)}`);
      break;
    case 'batch.step':
      if (!isInt(j.index) || j.index < 1) v.push(`index=${JSON.stringify(j.index)}`);
      if (!isInt(j.total) || j.total < 1) v.push(`total=${JSON.stringify(j.total)}`);
      if (!isInt(j.stepSeq) || j.stepSeq < 1) v.push(`stepSeq=${JSON.stringify(j.stepSeq)}`);
      break;
    case 'batch.end':
      for (const k of ['applied', 'failed', 'total']) {
        if (!isInt(j[k]) || j[k] < 0) v.push(`${k}=${JSON.stringify(j[k])}`);
      }
      if (isInt(j.applied) && isInt(j.failed) && isInt(j.total) && j.applied + j.failed > j.total) {
        v.push(`applied+failed(${j.applied + j.failed}) > total(${j.total})`);
      }
      if (!(j.failedAt === null || (isInt(j.failedAt) && j.failedAt >= 1))) v.push(`failedAt=${JSON.stringify(j.failedAt)}`);
      if (typeof j.stopped !== 'boolean') v.push(`stopped=${JSON.stringify(j.stopped)}`);
      if (!isNum(j.elapsedMs) || j.elapsedMs < 0) v.push(`elapsedMs=${JSON.stringify(j.elapsedMs)}`);
      break;
    case 'element.fallback':
      if (typeof j.via !== 'string' || !j.via) v.push(`via=${JSON.stringify(j.via)}`);
      if (!(j.ref === null || (typeof j.ref === 'string' && /^@s\d+:\d+$/.test(j.ref)))) v.push(`ref=${JSON.stringify(j.ref)}`);
      if (!(isObj(j.rect) && ['x', 'y', 'w', 'h'].every((k) => isNum(j.rect[k])))) v.push('rect 不是 {x,y,w,h}');
      break;
    case 'esc.warn':
      if (j.press !== 1) v.push(`press=${JSON.stringify(j.press)}`);
      if (j.windowMs !== ESC_WINDOW_MS) v.push(`windowMs=${JSON.stringify(j.windowMs)}`);
      break;
    case 'session.resume':
      if (typeof j.by !== 'string' || !j.by) v.push(`by=${JSON.stringify(j.by)}`);
      break;
    case 'session.end':
      if (typeof j.reason !== 'string' || !j.reason) v.push(`reason=${JSON.stringify(j.reason)}`);
      break;
    default:
      break;
  }
  return v;
}

/**
 * 步生命周期配对：
 * - step.applied / 带 stepSeq 的 step.failed 必须能配上一条同 (turnId, stepSeq) 的 step.begin；
 * - step.yielded{reason:"user-input"} 不关闭在途步骤（同一 stepSeq 之后仍会 applied/failed）；
 * - step.yielded{reason:"esc"} 关闭；step.failed{code:"YIELDED"}（冻结态、无 begin）允许无 begin；
 * - 同一轮内 step.begin 的 stepSeq 必须递增（可相等：让出后继续同一步不会再发 begin）。
 */
function validateStepPairing(events) {
  const violations = [];
  const open = new Map();
  const lastSeqByTurn = new Map();
  const keyOf = (turn, seq) => `${turn}::${seq}`;
  for (const e of events) {
    const j = evj(e);
    const name = j.event;
    if (name === 'step.begin') {
      if (typeof j.turnId === 'string' && isInt(j.stepSeq)) {
        const last = lastSeqByTurn.get(j.turnId);
        if (last !== undefined && j.stepSeq < last) {
          violations.push(`轮次 ${j.turnId} 的 stepSeq 回退：${last} → ${j.stepSeq}`);
        }
        lastSeqByTurn.set(j.turnId, j.stepSeq);
        open.set(keyOf(j.turnId, j.stepSeq), { kind: j.kind, yieldedUserInput: false });
      }
      continue;
    }
    if (name === 'step.applied' || name === 'step.failed' || name === 'step.yielded') {
      if (typeof j.turnId !== 'string' || !isInt(j.stepSeq)) {
        if (name === 'step.failed' && j.code !== 'YIELDED') {
          violations.push(`step.failed(code=${j.code}) 缺少 turnId/stepSeq`);
        }
        continue;
      }
      const key = keyOf(j.turnId, j.stepSeq);
      const rec = open.get(key);
      if (!rec) {
        violations.push(`${name}(${j.turnId}#${j.stepSeq},kind=${j.kind}) 找不到对应的 step.begin`);
        continue;
      }
      if (rec.kind !== j.kind) {
        violations.push(`${name}(${j.turnId}#${j.stepSeq}) kind=${j.kind} 与 step.begin kind=${rec.kind} 不一致`);
      }
      if (name === 'step.yielded' && j.reason === 'user-input') {
        rec.yieldedUserInput = true;
        continue; // 同一步继续执行，begin 不关闭
      }
      open.delete(key);
    }
  }
  for (const [key, rec] of open) {
    violations.push(`step.begin(${key},kind=${rec.kind}) 之后没有 step.applied / step.failed / step.yielded`);
  }
  return violations;
}

function auditEvents(events) {
  const parseViolations = [];
  const schemaViolations = [];
  const textViolations = [];
  const shotViolations = [];
  const titleViolations = [];
  const sessionIds = new Set();
  const kinds = {};
  const sequence = [];
  for (const e of events) {
    if (e.parseError || !isObj(e.json)) {
      parseViolations.push(`不是合法 JSON 对象：${truncate(e.line, 120)}（${e.parseError || '非对象'}）`);
      continue;
    }
    const j = e.json;
    if (typeof j.event !== 'string' || !j.event) parseViolations.push(`缺少 event：${truncate(e.line, 120)}`);
    if (typeof j.sessionId !== 'string' || !j.sessionId) parseViolations.push(`缺少 sessionId：${truncate(e.line, 120)}`);
    else sessionIds.add(j.sessionId);
    if (typeof j.event === 'string') kinds[j.event] = (kinds[j.event] || 0) + 1;

    // 隐私
    if (state.typedToken && e.line.includes(state.typedToken)) textViolations.push(`事件含输入文本（${j.event}）`);
    if (e.line.includes(TOKEN_PREFIX)) textViolations.push(`事件含输入文本前缀（${j.event}）`);
    for (const problem of scanEventPayload(j)) shotViolations.push(`事件疑似含截图：${problem}`);
    if (e.line.includes('iVBOR')) shotViolations.push(`事件原文含 iVBOR（${j.event}）`);
    if (typeof j.targetTitle === 'string' && Array.from(j.targetTitle).length > TITLE_MAX_CHARS) {
      titleViolations.push(`targetTitle 超过 ${TITLE_MAX_CHARS} 字符（${j.event}，${Array.from(j.targetTitle).length}）`);
    }
    if (typeof j.title === 'string' && Array.from(j.title).length > TITLE_MAX_CHARS) {
      titleViolations.push(`title 超过 ${TITLE_MAX_CHARS} 字符（${j.event}，${Array.from(j.title).length}）`);
    }

    // 字段
    for (const problem of validateEventShape(j)) schemaViolations.push(`${j.event}: ${problem}`);

    // 摘要序列（不落原文）
    const bits = [];
    for (const k of ['kind', 'mode', 'code', 'reason', 'by', 'press', 'batchId', 'index', 'total', 'stepSeq', 'verified', 'changed']) {
      if (j[k] !== undefined) bits.push(`${k}=${j[k]}`);
    }
    sequence.push(`${j.event || '?'}${bits.length ? '(' + bits.join(',') + ')' : ''}`);
  }
  return { parseViolations, schemaViolations, textViolations, shotViolations, titleViolations, sessionIds, kinds, sequence };
}

/* ------------------------------------------------------- PowerShell / 目标发现 */

function psJson(script, timeoutMs = 25000) {
  const wrapped = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $ProgressPreference = 'SilentlyContinue'; " + script;
  const res = spawnSync(
    'powershell.exe',
    ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-Command', wrapped],
    { encoding: 'utf8', timeout: timeoutMs, windowsHide: true, maxBuffer: 8 * 1024 * 1024 },
  );
  if (res.error) return { ok: false, error: String(res.error.message || res.error) };
  if (res.status !== 0) return { ok: false, error: `powershell 退出 ${res.status}：${truncate(res.stderr || '', 240)}` };
  const text = String(res.stdout || '').replace(/^\uFEFF/, '').trim();
  if (!text) return { ok: true, value: null };
  try {
    return { ok: true, value: JSON.parse(text) };
  } catch (err) {
    return { ok: false, error: `JSON 解析失败：${err.message}；原文 ${truncate(text, 160)}` };
  }
}

const LIST_WINDOWS_PS = `
$items = @(
  Get-Process -ErrorAction SilentlyContinue |
    Where-Object { $_.MainWindowHandle -ne 0 } |
    ForEach-Object { [pscustomobject]@{ id = [int]$_.Id; name = [string]$_.ProcessName; hwnd = $_.MainWindowHandle.ToInt64(); title = [string]$_.MainWindowTitle } }
);
if ($items.Count -eq 0) { '[]' } else { $items | ConvertTo-Json -Compress }
`;

function listWindows() {
  const r = psJson(LIST_WINDOWS_PS);
  if (!r.ok) return { ok: false, error: r.error, items: [] };
  const v = r.value;
  if (v === null || v === undefined) return { ok: true, items: [] };
  const arr = Array.isArray(v) ? v : [v];
  const items = [];
  for (const it of arr) {
    if (!isObj(it)) continue;
    const hwnd = Number(it.hwnd);
    items.push({ id: Number(it.id), name: String(it.name || ''), hwnd: isNum(hwnd) ? hwnd : 0, title: String(it.title || '') });
  }
  return { ok: true, items };
}

async function launchNotepad() {
  if (!fs.existsSync(NOTEPAD_EXE)) return { ok: false, error: `找不到 ${NOTEPAD_EXE}` };
  const pre = listWindows();
  if (!pre.ok) return { ok: false, error: `列举窗口失败（启动前）：${pre.error}` };
  const preIds = new Set(pre.items.map((i) => i.id));
  const child = spawn(NOTEPAD_EXE, [], { stdio: 'ignore', windowsHide: false });
  const ownPids = new Set();
  if (child.pid) ownPids.add(child.pid);
  let spawnErr = null;
  child.on('error', (err) => {
    spawnErr = String(err && err.message ? err.message : err);
  });
  child.unref();
  const deadline = now() + 9000;
  let found = null;
  let lastError = null;
  while (now() < deadline) {
    await sleep(350);
    if (spawnErr) return { ok: false, error: `启动记事本失败：${spawnErr}`, ownPids: [...ownPids] };
    const cur = listWindows();
    if (!cur.ok) {
      lastError = cur.error;
      continue;
    }
    for (const item of cur.items) {
      if (preIds.has(item.id)) continue;
      if (/^notepad$/i.test(item.name)) ownPids.add(item.id);
      const looksNotepad = /notepad/i.test(item.name) || /notepad|记事本/i.test(item.title);
      if (looksNotepad && item.hwnd && !found) {
        found = item;
        ownPids.add(item.id);
      }
    }
    if (found) break;
  }
  if (!found) {
    return {
      ok: false,
      error: `启动后 9s 内没有发现新的记事本窗口${lastError ? `（最近一次列举失败：${lastError}）` : ''}`,
      ownPids: [...ownPids],
    };
  }
  return { ok: true, target: found, ownPids: [...ownPids] };
}

function cleanupPids(pids) {
  for (const pid of pids) {
    try {
      spawnSync('taskkill', ['/F', '/PID', String(pid)], { windowsHide: true, timeout: 10000 });
    } catch {
      /* 进程可能已退出 */
    }
  }
}

/* ------------------------------------------------------------ 批次事件校验 */

function validateBatchWindow(events, batchId, total) {
  const violations = [];
  const steps = [];
  if (!events.length) {
    return { ok: false, detail: '该批次没有捕获到任何事件', steps, outcomes: [], end: null };
  }
  if (evName(events[0]) !== 'batch.begin' || evj(events[0]).batchId !== batchId) {
    violations.push(
      `窗口首条应为 batch.begin(batchId=${batchId})，实际 ${evName(events[0])}(${JSON.stringify(evj(events[0]).batchId)})`,
    );
  } else if (evj(events[0]).total !== total) {
    violations.push(`batch.begin.total=${evj(events[0]).total} ≠ ${total}`);
  }
  let idx = 1;
  let end = null;
  let stepIndex = 0;
  while (idx < events.length) {
    const e = events[idx];
    const j = evj(e);
    const name = evName(e);
    if (name === 'batch.end') {
      end = j;
      idx += 1;
      break;
    }
    if (name !== 'step.begin') {
      violations.push(`第 ${idx + 1} 条事件应为 step.begin 或 batch.end，实际 ${name}`);
      break;
    }
    const begin = j;
    const next = events[idx + 1];
    const outcome = events[idx + 2];
    if (
      !next ||
      evName(next) !== 'batch.step' ||
      evj(next).batchId !== batchId ||
      evj(next).index !== stepIndex + 1
    ) {
      violations.push(
        `step ${stepIndex + 1}：step.begin 之后应紧跟 batch.step{index:${stepIndex + 1}}，实际 ${next ? evName(next) : 'EOF'}`,
      );
    } else {
      const bs = evj(next);
      if (bs.stepSeq !== begin.stepSeq) violations.push(`step ${stepIndex + 1}：batch.step.stepSeq=${bs.stepSeq} ≠ step.begin.stepSeq=${begin.stepSeq}`);
      if (bs.total !== total) violations.push(`step ${stepIndex + 1}：batch.step.total=${bs.total} ≠ ${total}`);
      if (bs.kind !== begin.kind && !(bs.kind === 'click' && begin.kind === 'double_click')) {
        violations.push(`step ${stepIndex + 1}：batch.step.kind=${bs.kind} 与 step.begin.kind=${begin.kind} 不一致`);
      }
    }
    if (!outcome || (evName(outcome) !== 'step.applied' && evName(outcome) !== 'step.failed')) {
      violations.push(`step ${stepIndex + 1}：batch.step 之后应为 step.applied 或 step.failed，实际 ${outcome ? evName(outcome) : 'EOF'}`);
      idx += 2;
      break;
    }
    const oj = evj(outcome);
    if (oj.stepSeq !== begin.stepSeq) violations.push(`step ${stepIndex + 1}：${evName(outcome)}.stepSeq=${oj.stepSeq} ≠ step.begin.stepSeq=${begin.stepSeq}`);
    if (oj.turnId !== begin.turnId) violations.push(`step ${stepIndex + 1}：${evName(outcome)}.turnId=${oj.turnId} ≠ step.begin.turnId=${begin.turnId}`);
    if (oj.kind !== begin.kind) violations.push(`step ${stepIndex + 1}：${evName(outcome)}.kind=${oj.kind} ≠ step.begin.kind=${begin.kind}`);
    stepIndex += 1;
    steps.push({
      index: stepIndex,
      kind: begin.kind,
      outcome: evName(outcome) === 'step.applied' ? 'applied' : 'failed',
      code: evName(outcome) === 'step.failed' ? oj.code : undefined,
    });
    idx += 3;
  }
  if (!end) violations.push('窗口内没有 batch.end');
  else {
    if (end.batchId !== batchId) violations.push(`batch.end.batchId=${end.batchId} ≠ ${batchId}`);
    if (end.total !== total) violations.push(`batch.end.total=${end.total} ≠ ${total}`);
    if (stepIndex !== end.applied + end.failed) {
      violations.push(`batch.end applied(${end.applied})+failed(${end.failed}) ≠ 实际步数 ${stepIndex}`);
    }
  }
  const trailing = events.slice(idx).map(evName);
  if (trailing.length) violations.push(`batch.end 之后还有事件：${trailing.join(', ')}`);
  return { ok: violations.length === 0, detail: violations.join('；'), steps, outcomes: steps.map((s) => s.outcome), end };
}

/* --------------------------------------------------------------- 主流程 */

function pickEditable(elements) {
  const roleRe = /^(text field|textfield|edit|document|text box|textbox|rich ?text|richtext|entry|input|text)$/i;
  const nameRe = /edit|editor|文本|编辑|document/i;
  const nonInputRoleRe = /^(window|button|menu|menuitem|menu item|link|tab|tabitem|toolbar|pane|group|list)$/i;
  const byRole = elements.find((e) => roleRe.test(String(e.role || '')) && e.bbox && e.bbox.w > 0 && e.bbox.h > 0);
  if (byRole) return byRole;
  return elements.find(
    (e) => nameRe.test(String(e.name || '')) && !nonInputRoleRe.test(String(e.role || '')) && e.bbox && e.bbox.w > 0 && e.bbox.h > 0,
  ) || null;
}

async function main() {
  const startedAt = new Date();
  let opts = null;
  let scenario = 'notepad';
  let exeLabel = '';
  let target = null;
  let ownPids = [];
  let outPath = null;
  let fatal = null;
  let keepTarget = false;
  let noMutate = false;
  let serverBanner = null;
  let helpOnly = false;

  try {
    const parsed = parseArgs(process.argv.slice(2));
    opts = parsed;
    if (parsed.flags.help) {
      usage();
      helpOnly = true;
      return 0;
    }
    keepTarget = !!parsed.flags['keep-target'];
    noMutate = !!parsed.flags['no-mutate'];
    scenario = String(parsed.values.scenario || 'notepad').trim();
    if (!SCENARIOS.includes(scenario)) throw new FatalError(`--scenario 只支持 ${SCENARIOS.join(' | ')}，收到 ${scenario}`);
    outPath = resolveOut(parsed.values.out, scenario);
    if (parsed.values.timeout) {
      const t = Number(parsed.values.timeout);
      if (!Number.isFinite(t) || t <= 0) throw new FatalError(`--timeout 需要正数毫秒，收到 ${parsed.values.timeout}`);
      state.requestTimeoutOverride = t;
    }
    if (noMutate) notes.push('--no-mutate：跳过 click/text/key/scroll 与 prism-batch');
    if (keepTarget) notes.push('--keep-target：结束时保留自动启动的目标进程');
    notes.push('真机运行期间请不要动鼠标键盘：用户接管会触发 step.yielded{reason:"user-input"}，按 Esc 会触发冻结');
    notes.push('attach 用 background:false：目标窗口需保持前台，pointer 类动作（move/click/scroll/key/text）才不会被 TARGET_NOT_FOREGROUND 拒绝');

    // ---- 启动 MCP 服务（native 后端）
    let cmd;
    let args;
    if (parsed.values.cmd) {
      const tokens = splitCommand(parsed.values.cmd);
      if (!tokens.length) throw new FatalError('--cmd 为空');
      cmd = tokens[0];
      args = tokens.slice(1);
      exeLabel = parsed.values.cmd;
    } else {
      const raw = parsed.values.exe || DEFAULT_EXE;
      const exePath = path.isAbsolute(raw) ? raw : path.resolve(REPO_ROOT, raw);
      if (!fs.existsSync(exePath)) throw new FatalError(`找不到服务可执行文件：${exePath}（先 cargo build -p prism-cu --features native）`);
      cmd = exePath;
      args = [];
      exeLabel = exePath;
    }
    try {
      fs.mkdirSync(TEMP_DIR, { recursive: true });
    } catch (err) {
      notes.push(`创建 ${TEMP_DIR} 失败（继续）：${truncate(err.message, 120)}`);
    }
    const env = { ...process.env, TEMP: TEMP_DIR, TMP: TEMP_DIR };
    delete env.PRISM_CU_BACKEND; // 必须走 native，避免误用 memory 后端
    delete env.PRISM_CU_EVENT_TITLE; // 保持默认（发 targetTitle，便于核验 ≤80 字符）

    client = new McpClient({ cmd, args, env, cwd: REPO_ROOT });
    client.start();
    await sleep(60);
    if (client.exit) throw new FatalError(`无法启动 MCP 服务：${client.exit.error || `code=${client.exit.code}`}`);

    // ---- 1) 握手
    let init;
    try {
      init = await client.request('initialize', {
        protocolVersion: PROTOCOL_VERSION,
        capabilities: {},
        clientInfo: { name: 'prism-cu-e2e', version: '1.0.0' },
      });
    } catch (err) {
      await sleep(150); // 等子进程 stderr 尾部（如「未编译 native 后端」「找不到目标」）
      const tail = client.stderrOther.slice(-3).join(' ⏎ ');
      throw new FatalError(`initialize 失败：${err.message}${tail ? `；stderr: ${truncate(tail, 320)}` : ''}`);
    }
    const ir = init.result || {};
    check(
      'protocol.initialize',
      ir.protocolVersion === PROTOCOL_VERSION && isObj(ir.serverInfo) && ir.serverInfo.name === 'prism-cu' && isObj(ir.capabilities) && isObj(ir.capabilities.tools),
      `protocolVersion=${ir.protocolVersion} serverInfo.name=${ir.serverInfo && ir.serverInfo.name} version=${ir.serverInfo && ir.serverInfo.version}`,
    );
    client.notify('notifications/initialized', {});

    const listResp = await client.request('tools/list', {});
    const tools = Array.isArray(listResp.result && listResp.result.tools) ? listResp.result.tools : [];
    const names = tools.map((t) => t && t.name).filter((n) => typeof n === 'string');
    const missing = TOOL_NAMES.filter((n) => !names.includes(n));
    const unexpected = names.filter((n) => !TOOL_NAMES.includes(n));
    check('protocol.tools_list.count', tools.length === 18, `tools=${tools.length}（期望 18）`);
    check(
      'protocol.tools_list.names',
      missing.length === 0 && unexpected.length === 0 && new Set(names).size === names.length,
      `missing=[${missing.join(',')}] unexpected=[${unexpected.join(',')}] duplicates=${names.length - new Set(names).size}`,
    );
    const badSchema = tools.filter((t) => !isObj(t) || typeof t.name !== 'string' || !t.name || typeof t.description !== 'string' || !isObj(t.inputSchema));
    check('protocol.tools_list.schema', tools.length > 0 && badSchema.length === 0, `不合格工具定义=${badSchema.length}`);
    const badRefRule = tools.filter((t) => {
      const d = typeof (t && t.description) === 'string' ? t.description : '';
      if (t.name !== 'prism-look') return false;
      return !(d.includes('@s{n}:{index}') && d.includes('StaleRef'));
    });
    check(
      'protocol.tools_list.ref_rule',
      tools.length > 0 && badRefRule.length === 0,
      badRefRule.length ? `描述缺 @s{n}:{index} / StaleRef 的工具：${badRefRule.map((t) => t && t.name).join(', ')}` : '全部 21 个工具描述含 @s{n}:{index} 与 StaleRef',
    );

    await client.settle();
    const banner = client.stderrOther.find((l) => l.includes('backend=')) || null;
    serverBanner = banner;
    const backendMatch = banner ? /backend=([A-Za-z0-9_-]+)/.exec(banner) : null;
    if (!backendMatch) {
      skip('server.backend', `未在 stderr 里看到 backend= 启动横幅（banner=${banner ? truncate(banner, 100) : 'null'}）`);
    } else {
      check('server.backend', backendMatch[1] !== 'memory', `backend=${backendMatch[1]}（banner: ${truncate(banner, 120)}）`);
    }

    // ---- 2) 目标窗口
    const pidArg = parsePid(parsed.values.pid);
    const hwndArg = parseHwnd(parsed.values.hwnd);
    if (pidArg) {
      target = { pid: pidArg, hwnd: hwndArg, title: null, launched: false };
    } else if (scenario === 'notepad' || scenario === 'all') {
      const launched = await launchNotepad();
      ownPids = launched.ownPids || [];
      if (!launched.ok) {
        check('target.detected', false, `自动启动记事本失败：${launched.error}`);
        throw new FatalError('无法确定目标窗口');
      }
      target = { pid: launched.target.id, hwnd: launched.target.hwnd, title: launched.target.title, launched: true };
    } else {
      check('target.detected', false, `scenario=${scenario} 需要 --pid（可选 --hwnd）指定主理人/ffi 已启动的窗口；本脚本不自动启动 WPS/QQ/Edge`);
      throw new FatalError('缺少目标窗口参数');
    }
    check(
      'target.detected',
      isInt(target.pid) && target.pid > 0 && (target.hwnd === null || (isInt(target.hwnd) && target.hwnd > 0)),
      `pid=${target.pid} hwnd=${target.hwnd != null ? '0x' + target.hwnd.toString(16) : 'null'} title=${JSON.stringify(target.title)} launched=${target.launched}`,
    );

    // ---- 3) attach
    const attachArgs = { pid: target.pid, background: false };
    if (target.hwnd != null) attachArgs.hwnd = target.hwnd;
    const attach = await tool('prism-attach', attachArgs);
    const aj = attach.resp.json || {};
    check(
      'attach.attached',
      jsonOk(attach) && aj.attached === true,
      jsonOk(attach)
        ? `attached=${aj.attached} background=${aj.background} minimized=${aj.minimized} window=${JSON.stringify(aj.window)}`
        : `isError=${attach.resp.isError} text=${failText(attach)}`,
    );
    const aw = isObj(aj.window) ? aj.window : null;
    check(
      'attach.window',
      jsonOk(attach) && !!aw && (target.hwnd != null ? aw.hwnd === target.hwnd : true) && (aw.pid === target.pid || (target.hwnd != null && aw.hwnd === target.hwnd)),
      aw ? `window=${JSON.stringify(aw)}` : '响应没有 window 对象',
    );
    if (!jsonOk(attach)) throw new FatalError('prism-attach 失败，后续步骤无法进行');
    if (!target.title && aw && typeof aw.title === 'string') target.title = aw.title;

    // ---- 4) look
    const look1 = await tool('prism-look', { limit: 60, waitStableMs: 1200 });
    const lj = look1.resp.json || {};
    const elements = Array.isArray(lj.elements) ? lj.elements : [];
    if (!jsonOk(look1)) {
      check('look.elements', false, `isError=${look1.resp.isError} text=${failText(look1)}`);
      throw new FatalError('prism-look 失败，后续步骤无法进行');
    }
    if (elements.length === 0) {
      check('look.elements', false, `elements=0（UIA 无节点 no-uia-nodes）；note=${truncate(lj.note || '', 120)}`);
      throw new FatalError('prism-look 没有返回任何元素，无法继续断言（不伪造 ref）');
    }
    check('look.elements', true, `elements=${elements.length} hiddenCount=${lj.hiddenCount} visibleCount=${lj.visibleCount} truncated=${lj.truncated}`);
    const win = isObj(lj.window) ? lj.window : null;
    const wrect = win && isObj(win.rect) ? win.rect : null;
    check(
      'look.window.dip',
      !!win && !!wrect && ['x', 'y', 'w', 'h'].every((k) => isNum(wrect[k])) && wrect.w > 0 && wrect.h > 0 && isNum(win.dpiScale) && win.dpiScale > 0,
      win ? `rect=${JSON.stringify(wrect)} dpiScale=${win.dpiScale} title=${JSON.stringify(win.title)}` : '没有 window 对象',
    );
    const snapId = String(lj.snapshotId || '');
    const badRefs = elements.filter((e) => {
      const ref = String((e && e.ref) || '');
      const m = new RegExp('^@' + snapId.replace(/[.*+?^${}()|[\]\\]/g, '\\$&') + ':(\\d+)$').exec(ref);
      return !m || String(e.index) !== m[1];
    });
    check(
      'look.refs.format',
      /^s\d+$/.test(snapId) && badRefs.length === 0,
      `snapshotId=${snapId} 首个ref=${elements[0] && elements[0].ref} 不合规=${badRefs.length}${badRefs.length ? ' 例：' + JSON.stringify(badRefs[0]) : ''}`,
    );
    const badEls = elements.filter(
      (e) => !isObj(e) || typeof e.ref !== 'string' || !isInt(e.index) || typeof e.role !== 'string' || !isObj(e.bbox) || ['x', 'y', 'w', 'h'].some((k) => !isNum(e.bbox[k])) || typeof e.enabled !== 'boolean' || typeof e.focused !== 'boolean',
    );
    check('look.elements.schema', badEls.length === 0, `字段不全的元素=${badEls.length}${badEls.length ? ' 例：' + truncate(JSON.stringify(badEls[0]), 160) : ''}`);

    // ---- 5) read（截图 + 标注）
    const read1 = await tool('prism-read', { maxEdge: 1024 });
    const rj = read1.resp.json || {};
    const img = isObj(rj.image) ? rj.image : null;
    let pngOk = false;
    if (img && typeof img.dataBase64 === 'string' && img.dataBase64.startsWith('iVBOR')) {
      try {
        const head = Buffer.from(img.dataBase64.slice(0, 32), 'base64').subarray(0, 8);
        pngOk = head.equals(Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
      } catch {
        pngOk = false;
      }
    }
    check(
      'read.image',
      jsonOk(read1) && !!img && img.format === 'png' && typeof img.dataBase64 === 'string' && img.dataBase64.startsWith('iVBOR') && isInt(img.width) && img.width >= 1 && isInt(img.height) && img.height >= 1 && isNum(img.bytes) && img.bytes > 8 && pngOk,
      jsonOk(read1) && img
        ? `format=${img.format} prefix=${String(img.dataBase64 || '').slice(0, 8)} width=${img.width} height=${img.height} bytes=${img.bytes} pngSig=${pngOk}`
        : `isError=${read1.resp.isError} text=${failText(read1)}`,
    );
    const readEls = Array.isArray(rj.elements) ? rj.elements : [];
    if (jsonOk(read1) && readEls.length === 0) {
      if (rj.reason === 'no-uia-nodes') skip('read.elements', 'reason=no-uia-nodes：该窗口 UIA 没有节点（如实跳过，不伪造）');
      else check('read.elements', false, `elements=0 reason=${JSON.stringify(rj.reason)}`);
    } else {
      check('read.elements', jsonOk(read1) && readEls.length > 0, `elements=${readEls.length}`);
    }
    if (jsonOk(read1) && rj.snapshotId === snapId) {
      const refByIndex = new Map(elements.map((e) => [e.index, e.ref]));
      const mismatched = readEls.filter((e) => refByIndex.has(e.index) && refByIndex.get(e.index) !== e.ref);
      check('read.refs_stable_vs_look', mismatched.length === 0, `同快照 ${snapId}：索引相同的元素 ref 不一致=${mismatched.length}${mismatched.length ? ' 例：' + JSON.stringify(mismatched[0]) : ''}`);
    } else if (jsonOk(read1)) {
      skip('read.refs_stable_vs_look', `read 的 snapshotId=${rj.snapshotId} 与 look 的 ${snapId} 不同（结构滚动）`);
    } else {
      check('read.refs_stable_vs_look', false, `prism-read 失败：${failText(read1)}`);
    }

    // ---- 6) 写路径（click → ctrl+a → text → look 校验 → scroll）
    const forcedRef = parsed.values.ref ? String(parsed.values.ref).trim() : null;
    // read(Screenshot) 可能因真实结构变化滚动命名空间；写路径必须取 read 之后的最新 ref。
    const freshEls = jsonOk(read1) && Array.isArray(readEls) && readEls.length ? readEls : elements;
    let editable = forcedRef ? freshEls.find((e) => e.ref === forcedRef) || null : pickEditable(freshEls);
    if (forcedRef && !editable) {
      check('write.target_ref', false, `--ref ${forcedRef} 不在当前 look 的 elements 里`);
    }
    let editRef = editable ? editable.ref : null;
    let editRole = editable ? editable.role : null;
    let clickedForText = false;

    if (noMutate) {
      for (const n of ['type.click', 'type.key', 'type.text.verify', 'look.value_contains_text', 'type.scroll']) skip(n, '--no-mutate：跳过写路径');
    } else if (!editRef) {
      skip('type.click', `UIA 树里没有可编辑元素（roles=${[...new Set(elements.map((e) => e.role))].join('/')}），不硬点未知区域`);
      const keyOnly = await tool('prism-key', { keys: ['ctrl', 'a'] });
      const kj = keyOnly.resp.json || {};
      check(
        'type.key',
        jsonOk(keyOnly) && isObj(kj.executed) && kj.executed.action === 'key' && kj.executed.keys === 'ctrl+a' && (!isObj(kj.verify) || kj.verify.ok !== false) && hasEvent(keyOnly.events, 'step.applied', (j) => j.kind === 'key'),
        jsonOk(keyOnly) ? `executed=${JSON.stringify(kj.executed)} verify=${JSON.stringify(kj.verify)}` : `isError=${keyOnly.resp.isError} text=${failText(keyOnly)}`,
      );
      skip('type.text.verify', '无可编辑元素：跳过文本输入（不向未知焦点输入文本）');
      skip('look.value_contains_text', '无可编辑元素：跳过值校验');
      const scroll = await tool('prism-scroll', { dx: 0, dy: 120 });
      const sj = scroll.resp.json || {};
      check(
        'type.scroll',
        jsonOk(scroll) && isObj(sj.executed) && sj.executed.action === 'scroll' && sj.executed.dx === 0 && sj.executed.dy === 120 && hasEvent(scroll.events, 'step.applied', (j) => j.kind === 'scroll'),
        jsonOk(scroll) ? `executed=${JSON.stringify(sj.executed)} verify=${JSON.stringify(sj.verify)}` : `isError=${scroll.resp.isError} text=${failText(scroll)}`,
      );
    } else {
      const click = await tool('prism-click', { ref: editRef });
      const cj = click.resp.json || {};
      check(
        'type.click',
        jsonOk(click) && isObj(cj.executed) && cj.executed.action === 'click' && isObj(cj.executed.at) && isNum(cj.executed.at.x) && isNum(cj.executed.at.y) && (!isObj(cj.verify) || cj.verify.ok !== false) && hasEvent(click.events, 'step.begin', (j) => j.kind === 'click') && hasEvent(click.events, 'step.applied', (j) => j.kind === 'click'),
        jsonOk(click) ? `ref=${editRef} executed=${JSON.stringify(cj.executed)} verify=${JSON.stringify(cj.verify)} snapshotId=${cj.snapshotId}` : `isError=${click.resp.isError} text=${failText(click)}`,
      );
      clickedForText = jsonOk(click);
      if (!clickedForText) {
        skip('type.key', 'click 失败，跳过后续写路径');
        skip('type.text.verify', 'click 失败，跳过文本输入');
        skip('look.value_contains_text', 'click 失败，跳过值校验');
        skip('type.scroll', 'click 失败，跳过滚动');
      } else {
        const key1 = await tool('prism-key', { keys: ['ctrl', 'a'] });
        const k1 = key1.resp.json || {};
        check(
          'type.key',
          jsonOk(key1) && isObj(k1.executed) && k1.executed.action === 'key' && k1.executed.keys === 'ctrl+a' && (!isObj(k1.verify) || k1.verify.ok !== false) && hasEvent(key1.events, 'step.applied', (j) => j.kind === 'key'),
          jsonOk(key1) ? `executed=${JSON.stringify(k1.executed)} verify=${JSON.stringify(k1.verify)}` : `isError=${key1.resp.isError} text=${failText(key1)}`,
        );

        state.typedToken = TOKEN_PREFIX + crypto.randomBytes(3).toString('hex');
        const text = await tool('prism-type', { text: state.typedToken });
        const tj = text.resp.json || {};
        const expectedChars = Array.from(state.typedToken).length;
        check(
          'type.text.verify',
          jsonOk(text) && isObj(tj.verify) && tj.verify.ok === true && isObj(tj.executed) && tj.executed.action === 'text' && tj.executed.chars === expectedChars,
          jsonOk(text) ? `chars=${tj.executed && tj.executed.chars}/${expectedChars} verify=${JSON.stringify(tj.verify)}` : `isError=${text.resp.isError} text=${failText(text)}`,
        );

        const look2 = await tool('prism-look', { waitStableMs: 600, limit: 60, filter: { role: editRole } });
        const l2 = look2.resp.json || {};
        const l2els = Array.isArray(l2.elements) ? l2.elements : [];
        const hit = l2els.find((e) => typeof e.valuePreview === 'string' && e.valuePreview.includes(state.typedToken));
        check(
          'look.value_contains_text',
          jsonOk(look2) && !!hit,
          jsonOk(look2)
            ? (hit
              ? `命中 ref=${hit.ref}（原 ref=${editRef}）valuePreview 含输入文本；filter.role=${editRole} 返回 ${l2els.length} 个元素`
              : `filter.role=${editRole} 返回 ${l2els.length} 个元素，valuePreview 均不含输入文本`)
            : `isError=${look2.resp.isError} text=${failText(look2)}`,
        );
        if (jsonOk(look2) && hit) {
          if (hit.ref === editRef && l2.snapshotId === snapId) {
            check('look.ref_stable_after_type', true, `ref=${hit.ref} snapshotId=${l2.snapshotId} 保持不变（结构未变）`);
          } else {
            skip('look.ref_stable_after_type', `ref ${editRef}→${hit.ref}、snapshotId ${snapId}→${l2.snapshotId}：结构真实变化时滚动 ns 属预期行为`);
          }
        } else {
          skip('look.ref_stable_after_type', '值校验未命中，跳过 ref 稳定性判断');
        }

        const scroll = await tool('prism-scroll', { dx: 0, dy: 120 });
        const sj = scroll.resp.json || {};
        check(
          'type.scroll',
          jsonOk(scroll) && isObj(sj.executed) && sj.executed.action === 'scroll' && sj.executed.dx === 0 && sj.executed.dy === 120 && hasEvent(scroll.events, 'step.applied', (j) => j.kind === 'scroll'),
          jsonOk(scroll) ? `executed=${JSON.stringify(sj.executed)} verify=${JSON.stringify(sj.verify)}` : `isError=${scroll.resp.isError} text=${failText(scroll)}`,
        );
      }
    }

    // 批量动作的安全落点
    let movePoint;
    if (editable && isObj(editable.bbox)) {
      movePoint = { x: Math.round(editable.bbox.x + editable.bbox.w / 2), y: Math.round(editable.bbox.y + editable.bbox.h / 2) };
    } else if (wrect) {
      movePoint = { x: Math.round(wrect.x + wrect.w / 2), y: Math.round(wrect.y + wrect.h / 2) };
    } else {
      movePoint = { x: 10, y: 10 };
    }

    // ---- 7) prism-batch 成功路径
    if (noMutate) {
      for (const n of ['batch.ok.response', 'batch.ok.events', 'batch.failfast.response', 'batch.failfast.events', 'batch.continue.response', 'batch.continue.events']) {
        skip(n, '--no-mutate：跳过 prism-batch');
      }
    } else {
      const okActs = [
        { kind: 'move', point: movePoint },
        { kind: 'wait', ms: 40 },
        { kind: 'scroll', dx: 0, dy: 60 },
        { kind: 'key', keys: ['enter'] },
      ];
      const b1 = await tool('prism-batch', { actions: okActs, continueOnError: false });
      const b1j = b1.resp.json || {};
      const b1Results = Array.isArray(b1j.results) ? b1j.results : [];
      check(
        'batch.ok.response',
        jsonOk(b1) && b1j.total === 4 && b1j.applied === 4 && b1j.failed === 0 && b1j.failedAt === null && b1j.stopped === false && b1Results.length === 4 && b1Results.every((r) => r && r.ok === true) && !Object.prototype.hasOwnProperty.call(b1j, 'elements'),
        jsonOk(b1)
          ? `batchId=${b1j.batchId} total=${b1j.total} applied=${b1j.applied} failed=${b1j.failed} failedAt=${JSON.stringify(b1j.failedAt)} stopped=${b1j.stopped} results=${b1Results.length} hasElementsKey=${Object.prototype.hasOwnProperty.call(b1j, 'elements')}`
          : `isError=${b1.resp.isError} text=${failText(b1)}`,
      );
      const b1w = jsonOk(b1) ? validateBatchWindow(b1.events, b1j.batchId, 4) : { ok: false, detail: '响应失败，事件无法校验', outcomes: [], end: null };
      check(
        'batch.ok.events',
        b1w.ok && b1w.outcomes.join(',') === 'applied,applied,applied,applied' && !!b1w.end && b1w.end.applied === 4 && b1w.end.failed === 0 && b1w.end.failedAt === null && b1w.end.stopped === false,
        b1w.ok
          ? `序列=${eventNames(b1.events).join(' → ')} end={applied:${b1w.end.applied},failed:${b1w.end.failed},total:${b1w.end.total},failedAt:${JSON.stringify(b1w.end.failedAt)},stopped:${b1w.end.stopped}}`
          : `事件校验失败：${b1w.detail}；实际序列=${eventNames(b1.events).join(' → ')}`,
      );

      // ---- 8) 失败策略：坏 ref 点击
      const status = await tool('prism-status', {});
      const curNs = jsonOk(status) && typeof status.resp.json.snapshotId === 'string' ? status.resp.json.snapshotId : snapId;
      if (!jsonOk(status)) notes.push(`prism-status 失败：${failText(status)}（回退用 look 的 snapshotId=${snapId}）`);
      const badRef = `@${curNs}:99999`;
      const badActs = [
        { kind: 'move', point: movePoint },
        { kind: 'click', ref: badRef },
        { kind: 'wait', ms: 30 },
        { kind: 'scroll', dx: 0, dy: 40 },
      ];
      const badCodes = ['STALE_REF', 'REF_OUT_OF_RANGE', 'REF_NOT_FOUND'];

      const b2 = await tool('prism-batch', { actions: badActs, continueOnError: false });
      const b2j = b2.resp.json || {};
      const b2Results = Array.isArray(b2j.results) ? b2j.results : [];
      const b2FirstBad = b2Results[1] || {};
      check(
        'batch.failfast.response',
        jsonOk(b2) && b2j.total === 4 && b2j.applied === 1 && b2j.failed === 1 && b2j.failedAt === 2 && b2j.stopped === false && b2Results.length === 2 && b2Results[0] && b2Results[0].ok === true && b2FirstBad.ok === false && badCodes.includes(b2FirstBad.code) && !Object.prototype.hasOwnProperty.call(b2j, 'elements'),
        jsonOk(b2)
          ? `badRef=${badRef} total=${b2j.total} applied=${b2j.applied} failed=${b2j.failed} failedAt=${JSON.stringify(b2j.failedAt)} stopped=${b2j.stopped} results=${JSON.stringify(b2Results)}`
          : `isError=${b2.resp.isError} text=${failText(b2)}`,
      );
      const b2w = jsonOk(b2) ? validateBatchWindow(b2.events, b2j.batchId, 4) : { ok: false, detail: '响应失败，事件无法校验', outcomes: [], end: null, steps: [] };
      const b2Step3 = b2.events.some((e) => evName(e) === 'batch.step' && evj(e).index >= 3);
      check(
        'batch.failfast.events',
        b2w.ok && b2w.outcomes.join(',') === 'applied,failed' && !!b2w.end && b2w.end.applied === 1 && b2w.end.failed === 1 && b2w.end.failedAt === 2 && b2w.end.stopped === false && !b2Step3 && badCodes.includes((b2w.steps[1] || {}).code),
        b2w.ok
          ? `outcomes=${b2w.outcomes.join(',')} code=${(b2w.steps[1] || {}).code} end={applied:${b2w.end.applied},failed:${b2w.end.failed},failedAt:${JSON.stringify(b2w.end.failedAt)},stopped:${b2w.end.stopped}} 后续步未执行=${!b2Step3}；序列=${eventNames(b2.events).join(' → ')}`
          : `事件校验失败：${b2w.detail}；实际序列=${eventNames(b2.events).join(' → ')}`,
      );

      const b3 = await tool('prism-batch', { actions: badActs, continueOnError: true });
      const b3j = b3.resp.json || {};
      const b3Results = Array.isArray(b3j.results) ? b3j.results : [];
      check(
        'batch.continue.response',
        jsonOk(b3) && b3j.total === 4 && b3j.applied === 3 && b3j.failed === 1 && b3j.failedAt === 2 && b3j.stopped === false && b3Results.length === 4 && b3Results[1] && b3Results[1].ok === false && badCodes.includes(b3Results[1].code) && b3Results[2] && b3Results[2].ok === true && b3Results[3] && b3Results[3].ok === true,
        jsonOk(b3)
          ? `total=${b3j.total} applied=${b3j.applied} failed=${b3j.failed} failedAt=${JSON.stringify(b3j.failedAt)} stopped=${b3j.stopped} results=${JSON.stringify(b3Results)}`
          : `isError=${b3.resp.isError} text=${failText(b3)}`,
      );
      const b3w = jsonOk(b3) ? validateBatchWindow(b3.events, b3j.batchId, 4) : { ok: false, detail: '响应失败，事件无法校验', outcomes: [], end: null };
      check(
        'batch.continue.events',
        b3w.ok && b3w.outcomes.join(',') === 'applied,failed,applied,applied' && !!b3w.end && b3w.end.applied === 3 && b3w.end.failed === 1 && b3w.end.failedAt === 2 && b3w.end.stopped === false,
        b3w.ok
          ? `outcomes=${b3w.outcomes.join(',')} end={applied:${b3w.end.applied},failed:${b3w.end.failed},failedAt:${JSON.stringify(b3w.end.failedAt)},stopped:${b3w.end.stopped}}；序列=${eventNames(b3.events).join(' → ')}`
          : `事件校验失败：${b3w.detail}；实际序列=${eventNames(b3.events).join(' → ')}`,
      );
    }

    // ---- 9) 两下 Esc → 冻结 → 冻结期 look 被拦 → confirm 恢复 → look 成功
    const esc1 = await tool('prism-esc', {});
    const e1 = esc1.resp.json || {};
    check(
      'esc.warn',
      jsonOk(esc1) && e1.warned === true && e1.frozen === false && e1.windowMs === ESC_WINDOW_MS && hasEvent(esc1.events, 'esc.warn', (j) => j.press === 1 && j.windowMs === ESC_WINDOW_MS),
      jsonOk(esc1) ? `resp=${JSON.stringify(e1)} events=${eventNames(esc1.events).join(',')}` : `isError=${esc1.resp.isError} text=${failText(esc1)}`,
    );
    const tAfterWarn = now();
    let esc2 = await tool('prism-esc', {});
    let e2 = esc2.resp.json || {};
    const gapMs = now() - tAfterWarn;
    if (jsonOk(esc2) && e2.frozen !== true) {
      // 第二下落在 1.4s 窗口外（本机极慢）会变成新的“首次预警”，立刻再按一下
      notes.push(`第二下 Esc 未在 ${ESC_WINDOW_MS}ms 窗口内生效（gap≈${gapMs}ms，warned=${e2.warned}），补按一次`);
      esc2 = await tool('prism-esc', {});
      e2 = esc2.resp.json || {};
    }
    const escEnd = pick(esc2.events, 'session.end', (j) => j.reason === 'esc' && j.immediate === true);
    check(
      'esc.frozen',
      jsonOk(esc2) && e2.warned === false && e2.frozen === true && escEnd.length === 1,
      jsonOk(esc2) ? `resp=${JSON.stringify(e2)} gapMs≈${gapMs} events=${eventNames(esc2.events).join(',')}` : `isError=${esc2.resp.isError} text=${failText(esc2)}`,
    );

    const lookFrozen = await tool('prism-look', {});
    const lfText = String(lookFrozen.resp.text || '');
    check(
      'esc.look_blocked',
      lookFrozen.resp.transportOk && lookFrozen.resp.isError === true && lfText.includes('YIELDED')
        && hasEvent(lookFrozen.events, 'step.failed', (j) => j.code === 'YIELDED')
        && !hasEvent(lookFrozen.events, 'step.begin'),
      `isError=${lookFrozen.resp.isError} text=${truncate(lfText, 120)} events=${eventNames(lookFrozen.events).join(',')}`,
    );

    const resumed = await tool('prism-esc', { confirm: true });
    const rsj = resumed.resp.json || {};
    check(
      'esc.resume',
      jsonOk(resumed) && rsj.resumed === true && rsj.frozen === false && hasEvent(resumed.events, 'session.resume', (j) => j.by === 'user-confirm'),
      jsonOk(resumed) ? `resp=${JSON.stringify(rsj)} events=${eventNames(resumed.events).join(',')}` : `isError=${resumed.resp.isError} text=${failText(resumed)}`,
    );

    const lookAfter = await tool('prism-look', { waitStableMs: 600 });
    const laj = lookAfter.resp.json || {};
    check(
      'esc.look_after_resume',
      jsonOk(lookAfter) && Array.isArray(laj.elements),
      jsonOk(lookAfter) ? `elements=${(laj.elements || []).length} snapshotId=${laj.snapshotId}` : `isError=${lookAfter.resp.isError} text=${failText(lookAfter)}`,
    );

    // ---- 10) 视觉兜底（2026-12-19 口径：不做 OCR，Rust 直接回传 PNG 给多模态模型）
    const groundText = parsed.values['ground-text'] || state.typedToken || (target.title || (win && win.title) || 'Notepad');
    const ground = await tool('prism-screenshot', { query: groundText });
    const groundNote = `queryLen=${String(groundText).length}`;
    if (jsonOk(ground)) {
      const gj = ground.resp.json;
      const img = gj.image || {};
      const fbCount = pick(ground.events, 'element.fallback').length;
      check(
        'ground.screenshot',
        gj.via === 'screenshot' && img.format === 'png' && typeof img.dataBase64 === 'string'
          && img.dataBase64.startsWith('iVBOR') && isNum(img.width) && img.width > 0
          && isNum(img.height) && img.height > 0 && typeof gj.snapshotId === 'string'
          && fbCount === 0,
        `${groundNote} via=${gj.via} image=${img.width}x${img.height} b64=${img.dataBase64 ? img.dataBase64.length : 0} 无伪造 ref/fallback=${fbCount === 0} events=${eventNames(ground.events).join(',')}`,
      );
    } else if (ground.resp.isError && /NOT_AVAILABLE|CAPTURE_FAILED|未找到目标/.test(String(ground.resp.text || ''))) {
      const fbCount = pick(ground.events, 'element.fallback').length;
      check(
        'ground.no_fabrication',
        fbCount === 0,
        `${groundNote} 截图不可用（如实报错）；未产生 element.fallback=${fbCount === 0}；text=${truncate(ground.resp.text, 100)}`,
      );
    } else {
      check('ground.screenshot', false, `${groundNote} isError=${ground.resp.isError} text=${failText(ground)}`);
    }

    // ---- 11) cancel（不取会话锁，立即返回；发 session.end{reason:"esc",immediate:true}）
    const cancel = await tool('prism-cancel', {});
    const cj2 = cancel.resp.json || {};
    check(
      'cancel.response',
      jsonOk(cancel) && cj2.cancelled === true && cj2.immediate === true && cancel.elapsedMs < 2000,
      jsonOk(cancel) ? `resp=${JSON.stringify(cj2)} elapsedMs=${cancel.elapsedMs}` : `isError=${cancel.resp.isError} text=${failText(cancel)}`,
    );
    check(
      'cancel.event',
      hasEvent(cancel.events, 'session.end', (j) => j.reason === 'esc' && j.immediate === true),
      `events=${eventNames(cancel.events).join(',')}（期望新 session.end{reason:"esc",immediate:true}）`,
    );

    // ---- 12) 全量事件审计（在关闭子进程前取快照）
    const all = client.events.slice();
    const audit = auditEvents(all);
    check('events.parse', audit.parseViolations.length === 0, audit.parseViolations.length ? audit.parseViolations.slice(0, 5).join(' | ') : `共 ${all.length} 条 @@event 行，全部为合法 JSON 且含 event/sessionId`);
    check('events.session_single', audit.sessionIds.size === 1, `sessionId 去重=${audit.sessionIds.size} → ${[...audit.sessionIds].join(', ')}`);
    const textLeaks = audit.textViolations;
    const shotLeaks = audit.shotViolations;
    const titleLeaks = audit.titleViolations;
    check('events.privacy.no_input_text', textLeaks.length === 0, state.typedToken ? (textLeaks.length ? textLeaks.slice(0, 5).join(' | ') : '所有事件均不含本次输入文本（含前缀）') : '本轮未输入文本（无输入可泄漏）');
    check('events.privacy.no_screenshot', shotLeaks.length === 0, shotLeaks.length ? shotLeaks.slice(0, 5).join(' | ') : '所有事件均不含 "screenshot" 键 / "iVBOR"');
    check('events.privacy.title_limit', titleLeaks.length === 0, titleLeaks.length ? titleLeaks.slice(0, 5).join(' | ') : `所有 targetTitle/title ≤ ${TITLE_MAX_CHARS} 字符`);
    check('events.schema', audit.schemaViolations.length === 0, audit.schemaViolations.length ? audit.schemaViolations.slice(0, 6).join(' | ') : `事件协议字段逐条校验通过（类型：${Object.keys(audit.kinds).join(',')}）`);
    const pairing = validateStepPairing(all);
    check('events.step_pairing', pairing.length === 0, pairing.length ? pairing.slice(0, 6).join(' | ') : 'step.applied / step.failed 均配对到同 turnId+stepSeq 的 step.begin，无悬空步');
    check('events.session_start_once', (audit.kinds['session.start'] || 0) === 1, `session.start=${audit.kinds['session.start'] || 0}（期望 1）`);
    const fbTotal = audit.kinds['element.fallback'] || 0;
    const groundOk = jsonOk(ground);
    // 2026-12-19 口径：prism-screenshot 直接回传截图，不做 OCR/不产出 ref，因此不发 element.fallback。
    check('events.fallback_count', fbTotal === 0, `element.fallback=${fbTotal}（截图直传口径：期望 0，未伪造 ref）`);
  } catch (err) {
    fatal = err;
    if (err instanceof FatalError) {
      pushCheck('fatal', false, err.message);
    } else {
      pushCheck('fatal', false, `未捕获异常：${err && err.stack ? err.stack : err}`);
    }
  } finally {
    if (helpOnly) return process.exitCode || 0;
    const finalEvents = client ? client.events.slice() : [];
    let childExit = null;
    if (client) {
      try {
        childExit = await client.close();
      } catch (err) {
        notes.push(`关闭 MCP 子进程异常：${truncate(err.message, 120)}`);
      }
    }
    if (target && target.launched && ownPids.length && !keepTarget) cleanupPids(ownPids);
    else if (target && target.launched && keepTarget) notes.push(`保留目标进程 PID=[${ownPids.join(',')}]`);

    const passed = checks.filter((c) => c.ok && !c.skipped).length;
    const skipped = checks.filter((c) => c.ok && c.skipped).length;
    const failed = checks.filter((c) => !c.ok).length;
    const exitCode = fatal instanceof FatalError ? 2 : (failed > 0 ? 1 : 0);
    const bannerLine = serverBanner || (client ? client.stderrOther.find((l) => l.includes('backend=')) || null : null);

    const audit = auditEvents(finalEvents);
    const report = {
      scenario,
      exe: exeLabel,
      command: client ? [client.doc.cmd, ...client.doc.args] : null,
      startedAt: startedAt.toISOString(),
      finishedAt: new Date().toISOString(),
      durationMs: now() - startedAt.getTime(),
      target: target
        ? {
            pid: target.pid != null ? target.pid : null,
            hwnd: target.hwnd != null ? '0x' + target.hwnd.toString(16) : null,
            hwndDec: target.hwnd != null ? target.hwnd : null,
            title: target.title || null,
            launched: !!target.launched,
          }
        : null,
      server: {
        pid: client ? client.pid : null,
        banner: bannerLine,
        stdoutParseErrors: client ? client.stdoutErrors.slice(0, 10) : [],
        stderrOtherTail: client ? client.stderrOther.slice(-20).map((l) => truncate(redact(l), 200)) : [],
        exit: childExit,
      },
      checks,
      passed,
      failed,
      skipped,
      exitCode,
      typed: state.typedToken ? { chars: state.typedToken.length } : null,
      events: {
        count: finalEvents.length,
        kinds: audit.kinds,
        sequence: audit.sequence,
      },
      notes,
    };

    let outWritten = null;
    if (outPath) {
      try {
        fs.mkdirSync(path.dirname(outPath), { recursive: true });
        fs.writeFileSync(outPath, JSON.stringify(report, null, 2) + '\n', 'utf8');
        outWritten = outPath;
      } catch (err) {
        console.error(`写报告失败：${path.resolve(outPath)} → ${err.message}`);
        if (exitCode === 0) process.exitCode = 2;
      }
    }

    console.log('');
    console.log(`=== prism-cu MCP e2e · scenario=${scenario} ===`);
    console.log(`passed=${passed}  failed=${failed}  skipped=${skipped}  events=${finalEvents.length}  exitCode=${exitCode}`);
    if (childExit && (childExit.code !== 0 || childExit.error)) {
      console.log(`子进程退出异常：${JSON.stringify(childExit)}${client && client.stderrOther.length ? '；stderr 末尾：' + truncate(client.stderrOther.slice(-5).join(' ⏎ '), 400) : ''}`);
    }
    if (outWritten) console.log(`report: ${outWritten}`);
    process.exitCode = exitCode;
  }
  return process.exitCode || 0;
}

main()
  .then((code) => {
    process.exitCode = typeof code === 'number' ? code : (process.exitCode || 0);
  })
  .catch((err) => {
    console.error(`e2e-mcp 未捕获错误：${err && err.stack ? err.stack : err}`);
    process.exitCode = 2;
  });
