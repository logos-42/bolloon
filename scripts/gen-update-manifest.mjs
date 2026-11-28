/**
 * 生成 Tauri v2 更新清单 (latest.json)
 *
 * 用法:
 *   node scripts/gen-update-manifest.mjs \
 *     --bundle-dir rust/app-tauri/src-tauri/target/release/bundle \
 *     --version 0.7.12 \
 *     --notes "修复更新流程" \
 *     --base-url https://bolloon.cn/update/macos/0.7.12 \
 *     [--out latest.json] [--date 2026-11-20T12:00:00Z]
 */
import * as fs from 'node:fs';
import * as path from 'node:path';

function parseArgs(argv) {
  const a = {};
  for (let i = 0; i < argv.length; i++) {
    const m = argv[i].match(/^--([\w-]+)$/);
    if (m) {
      a[m[1]] = argv[i + 1];
      i++;
    }
  }
  const need = (k) => {
    if (!a[k]) throw new Error(`缺少必需参数 --${k}`);
    return a[k];
  };
  return {
    bundleDir: a['bundle-dir'] || 'rust/app-tauri/src-tauri/target/release/bundle',
    version: a['version'] || '',
    notes: a['notes'] || '',
    baseUrl: (a['base-url'] || 'https://releases.bolloon.app/update').replace(/\/$/, ''),
    out: a['out'] || 'latest.json',
    date: a['date'],
  };
}

export function inferPlatformKey(rel) {
  const lower = rel.toLowerCase().replace(/\\/g, '/');
  let target = null;
  if (lower.includes('/macos/') || lower.endsWith('.app.tar.gz') || lower.includes('.app.')) target = 'darwin';
  else if (lower.includes('/nsis/') || lower.endsWith('.nsis') || lower.includes('-setup')) target = 'windows';
  else if (lower.includes('/appimage/') || lower.endsWith('.appimage')) target = 'linux';
  if (!target) return null;
  let arch = 'x86_64';
  if (/aarch64/.test(lower)) arch = 'aarch64';
  else if (/arm64/.test(lower)) arch = 'aarch64';
  else if (/x64/.test(lower) || /x86_64/.test(lower)) arch = 'x86_64';
  else if (/universal/.test(lower)) return 'darwin-universal';
  return `${target}-${arch}`;
}

function walk(dir, out = []) {
  for (const ent of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, ent.name);
    if (ent.isDirectory()) walk(p, out);
    else out.push(p);
  }
  return out;
}

function main() {
  const args = parseArgs(process.argv.slice(2));
  if (!args.version) {
    try {
      const conf = JSON.parse(fs.readFileSync('rust/app-tauri/src-tauri/tauri.conf.json', 'utf8'));
      args.version = conf.version;
    } catch {
      // ignore
    }
  }
  if (!args.version) throw new Error('无法确定版本: 传 --version 或在 tauri.conf.json 提供');

  const all = walk(args.bundleDir).filter((f) => f.endsWith('.sig'));
  const platforms = {};
  const warnings = [];
  for (const sig of all) {
    const artifact = sig.slice(0, -4);
    if (!fs.existsSync(artifact)) {
      warnings.push(`跳过: 找不到产物本体 ${artifact}`);
      continue;
    }
    const rel = path.relative(args.bundleDir, artifact).replace(/\\/g, '/');
    const key = inferPlatformKey(rel);
    if (!key) {
      warnings.push(`跳过: 无法推断平台键 ${artifact}`);
      continue;
    }
    platforms[key] = {
      signature: fs.readFileSync(sig, 'utf8').trim(),
      url: `${args.baseUrl}/${rel}`,
    };
    console.error(`  + ${key} -> ${platforms[key].url}`);
  }
  const keys = Object.keys(platforms);
  if (keys.length === 0) {
    throw new Error('未在 bundle 目录找到任何 .sig 更新包。请先 cargo tauri build 且配置 plugins.updater。');
  }
  const manifest = {
    version: args.version,
    notes: args.notes,
    pub_date: args.date || new Date().toISOString(),
    platforms,
  };
  fs.writeFileSync(args.out, JSON.stringify(manifest, null, 2) + '\n');
  console.error(`\n✓ 清单已写入 ${args.out} (${keys.length} 个平台: ${keys.join(', ')})`);
  if (warnings.length) {
    console.error('⚠ 警告:');
    warnings.forEach((w) => console.error('   ' + w));
  }
}

if (process.argv[1] && process.argv[1].includes('gen-update-manifest')) main();
