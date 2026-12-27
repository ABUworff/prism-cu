#!/usr/bin/env node
import { execSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
process.chdir(root);

const tracked = execSync('git ls-files', { encoding: 'utf8' }).split(/\r?\n/).filter(Boolean);

const mdFiles = tracked.filter((f) => /\.md$/i.test(f));
if (mdFiles.length !== 1 || mdFiles[0].toLowerCase() !== 'readme.md') {
  console.error('[publish-gate] 仓库只允许根 README.md，当前 md 文件：', mdFiles);
  process.exit(1);
}

const forbiddenWords = [
  /relay/i,
  /rscu/i,
  /作为AI/,
  /作为人工智能/,
  /免责声明/,
  /仅供参考/,
  /风险自负/,
  /AI生成/,
  /Generated with/i,
  /Co-Authored-By:.*(Claude|GPT|AI|WorkBuddy|Bot)/i,
  /APP-CONTRACT/,
  /INTERNAL-CONTRACT/,
  /HANDOFF/i,
  /\b[A-Za-z]:[\\/]/,
  /\/(?:Users|home)\/[^/\s"']+/,
  /wrb/i,
  /cu-trae/i,
  /batch3/i,
  /KimiCU/i,
  /任务书/,
  /契约\s*[0-9§]/,
  /规格\s*[0-9]/,
  /作为大模型/,
  /概不负责/,
  /不构成.{0,8}建议/,
  /[\w.+-]+@(qq|163|126|gmail|outlook|hotmail|foxmail)\.com/i
];

const textExt = /\.(rs|toml|html|css|js|cjs|mjs|json|md|txt|rc|lock)$/i;
const errors = [];
for (const f of tracked) {
  if (f === 'tools/check-publish.mjs') continue; // 检查器自身含规则字面量，跳过正文自匹配
  if (!fs.existsSync(f)) continue; // 已删除但尚未暂存的文件跳过
  if (!textExt.test(f) && !f.startsWith('LICENSE')) continue;
  const content = fs.readFileSync(f, 'utf8');
  for (const re of forbiddenWords) {
    if (re.test(content)) errors.push(f + ' 命中规则 ' + re);
  }
}

let logText = '';
try {
  logText = execSync('git log --format=%B', { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
} catch {
  logText = '';
}
for (const re of forbiddenWords) {
  if (re.test(logText)) errors.push('git commit message 命中规则 ' + re);
}
if (/co-authored-by/i.test(logText)) errors.push('commit message 含 Co-authored-by trailer');

const localFiles = [];
function walk(dir) {
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    if (ent.name === '.git' || ent.name === 'target' || ent.name === 'dist') continue;
    const full = path.join(dir, ent.name);
    if (ent.isDirectory()) walk(full);
    else localFiles.push(path.relative(root, full).replace(/\\/g, '/'));
  }
}
walk('.');
const strayMd = localFiles.filter((f) => /\.md$/i.test(f) && f.toLowerCase() !== 'readme.md');
if (strayMd.length) errors.push('工作区内存在多余 md 文件：' + strayMd.join(', '));

if (errors.length) {
  console.error('[publish-gate] 未通过：\n' + errors.join('\n'));
  process.exit(1);
}
console.log('[publish-gate] 通过：仅 README.md 一个 md，跟踪文件 ' + tracked.length + ' 个，无禁用词或 AI 署名。');
