// 订阅用量前端单测：从 index.html / classic.html 抽出 <quota> 段落，验证百分比、倒计时、陈旧提示与转义。
// 运行：node --test tests/*.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (file) => readFileSync(new URL("../" + file, import.meta.url), "utf8");
const block = (file) => {
  const m = read(file).match(/\/\/ <quota>[^\n]*\n([\s\S]*?)\/\/ <\/quota>/);
  assert.ok(m, file + " 里找不到 <quota> 段落");
  return m[0];
};
const load = (file) => {
  // h() 取页面里真正在用的那一份，保证“经 h() 转义”测的是页面代码
  const hm = read(file).match(/function h\(s\)\{[^\n]*\}|const h = s => [^\n]*;/);
  assert.ok(hm, file + " 里找不到 h()");
  const sCol = (id) => "var(--" + String(id || "").split("@")[0] + ")";
  return new Function(hm[0] + "\nconst sCol=" + sCol.toString() + ";\n" + block(file) +
    "\nreturn {quotaPct,quotaLevel,quotaReset,quotaAge,quotaHtml,quotaSort,quotaFill};")();
};

const MIN = 60e3, HOUR = 3600e3;
const NOW = new Date(2026, 11, 9, 12, 0, 0).getTime();

test("两个页面的 <quota> 段落一致", () => {
  assert.equal(block("index.html"), block("classic.html"));
});

for (const file of ["index.html", "classic.html"]) {
  const { quotaPct, quotaLevel, quotaReset, quotaAge, quotaHtml, quotaSort, quotaFill } = load(file);
  const mk = (over = {}, win = {}) => [{ id: "app", label: "Claude", plan: "max", at: NOW - MIN,
    windows: [{ key: "seven_day", label: "通用", used: 23.5, resets_at: NOW + 2.5 * HOUR, est: false, ...win }], ...over }];

  test(file + "：百分比取整与着色阈值", () => {
    assert.equal(quotaPct(23.5), 24);
    assert.equal(quotaPct(-5), 0);
    assert.equal(quotaPct(250), 100);
    for (const bad of [null, undefined, "", "x", NaN, {}]) assert.equal(quotaPct(bad), null);
    assert.equal(quotaLevel(null), "na");
    assert.equal(quotaLevel(79), "ok");
    assert.equal(quotaLevel(80), "warn");
    assert.equal(quotaLevel(94), "warn");
    assert.equal(quotaLevel(95), "crit");
    assert.equal(quotaLevel(100), "crit");
  });

  test(file + "：倒计时文案", () => {
    assert.equal(quotaReset(NOW + 2.5 * HOUR, NOW, false), "2 小时 30 分后重置");
    assert.equal(quotaReset(NOW + 2 * HOUR, NOW, false), "2 小时后重置");
    assert.equal(quotaReset(NOW + 12 * MIN, NOW, false), "12 分后重置");
    assert.equal(quotaReset(NOW + 20e3, NOW, false), "不到 1 分钟后重置");
    assert.equal(quotaReset(NOW + 48 * HOUR, NOW, false), "48 小时后重置");
    assert.equal(quotaReset(null, NOW, false), "");
    assert.equal(quotaReset(undefined, NOW, false), "");
    assert.equal(quotaReset("abc", NOW, false), "");
  });

  test(file + "：已过期的 resets_at", () => {
    assert.equal(quotaReset(NOW - 1, NOW, false), "已过重置时间");
    assert.equal(quotaReset(NOW, NOW, true), "已过重置时间");
    const html = quotaHtml(mk({}, { resets_at: NOW - HOUR }), NOW);
    assert.match(html, /class="qw ok exp"/);
    assert.match(html, /已过重置时间/);
  });

  test(file + "：est 有重置点 → 前面标“约”", () => {
    assert.equal(quotaReset(NOW + 3 * HOUR, NOW, true), "约 3 小时后重置");
    assert.match(quotaHtml(mk({}, { used: 0, est: true, resets_at: NOW + 3 * HOUR }), NOW), /约 3 小时后重置/);
  });

  test(file + "：est 且 resets_at 为 null：用量未知 → 无最新数据；旧数据 used=0 → 窗口未开始", () => {
    assert.equal(quotaReset(null, NOW, true), "无最新数据");
    assert.equal(quotaReset(null, NOW, true, null), "无最新数据");
    assert.equal(quotaReset(null, NOW, true, 0), "窗口未开始");
    assert.equal(quotaReset(null, NOW, true, 30), "无最新数据");
    assert.equal(quotaReset(null, NOW, false, null), "");
    const html = quotaHtml(mk({}, { used: null, est: true, resets_at: null }), NOW);
    assert.match(html, /无最新数据/);
    assert.doesNotMatch(html, /约|后重置|窗口未开始/);
    assert.match(html, /剩余 —/);
    assert.match(html, /class="qw na"/);
    // 旧数据兼容：used 恰为 0 的 est 窗口仍显示“窗口未开始”
    const old = quotaHtml(mk({}, { used: 0, est: true, resets_at: null }), NOW);
    assert.match(old, /窗口未开始/);
    assert.match(old, /剩余 100%/);
  });

  test(file + "：est 且 used 为 null 但有重置点 → 仍是“约 … 重置”", () => {
    assert.match(quotaHtml(mk({}, { used: null, est: true, resets_at: NOW + 3 * HOUR }), NOW), /剩余 —<\/b> · 约 3 小时后重置/);
  });

  test(file + "：卡片排序 Codex | Antigravity | Claude，组内保持原顺序", () => {
    const ids = (l) => quotaSort(l).map((q) => q.id);
    const mkq = (...xs) => xs.map((id) => ({ id }));
    assert.deepEqual(ids(mkq("agy", "codex", "app", "cli")), ["codex", "agy", "app", "cli"]);
    assert.deepEqual(ids(mkq("codex", "ds", "agy", "qwen", "app")), ["codex", "agy", "ds", "qwen", "app"]);
    // 多设备：按去掉 @设备 后缀的基础 id 分组
    assert.deepEqual(ids(mkq("agy@B", "codex@A", "app@A", "codex@B", "cli@B", "agy@A")),
      ["codex@A", "codex@B", "agy@B", "agy@A", "app@A", "cli@B"]);
    assert.deepEqual(ids(mkq("codex@A", "app")), ["codex@A", "app"]);
    // 不修改入参
    const src = mkq("agy", "app"); quotaSort(src); assert.deepEqual(ids(src.slice()), ["agy", "app"]); assert.equal(src[0].id, "agy");
    // 畸形输入不抛错：非数组原样返回，数组里的非法项归入 Claude 组（最后）并保持相对顺序
    for (const bad of [undefined, null, {}, "x", 5]) assert.doesNotThrow(() => quotaSort(bad));
    assert.equal(quotaSort(null), null);
    const weird = [{ id: "agy" }, null, 3, "x", {}, { id: 7 }, { id: "codex" }, { id: null }];
    assert.doesNotThrow(() => quotaSort(weird));
    assert.deepEqual(quotaSort(weird), [{ id: "codex" }, { id: "agy" }, null, 3, "x", {}, { id: 7 }, { id: null }]);
    assert.doesNotThrow(() => quotaHtml(quotaSort(weird), NOW));
    // 排序后渲染顺序即卡片顺序
    const html = quotaHtml(quotaSort([{ id: "agy", label: "AG" }, { id: "codex", label: "CX" }, { id: "app", label: "CL" }]), NOW);
    assert.ok(html.indexOf("CX") < html.indexOf("AG") && html.indexOf("AG") < html.indexOf("CL"));
  });

  test(file + "：Claude 卡片只显示周额度（不显示 5 小时），其它档位不受影响", () => {
    const wins = [{ key: "five_hour", label: "5 小时", used: 10, resets_at: NOW + HOUR, est: false },
      { key: "seven_day", label: "通用", used: 20, resets_at: NOW + 50 * HOUR, est: false }];
    const cl = quotaHtml([{ id: "app", label: "Claude", at: NOW, windows: wins }], NOW);
    assert.match(cl, /通用/);
    assert.doesNotMatch(cl, /5 小时/);
    const cx = quotaHtml([{ id: "codex", label: "Codex", at: NOW, windows: wins }], NOW);
    assert.match(cx, /5 小时/);
    assert.match(cx, /通用/);
    // 只有 5 小时窗口的 Claude 卡片：补一行“无最新数据”的通用，加上占位行，仍是两行高
    const only5 = quotaHtml([{ id: "app", label: "Claude", at: NOW, windows: wins.slice(0, 1) }], NOW);
    assert.doesNotMatch(only5, /5 小时/);
    assert.match(only5, /通用<\/span>.*剩余 —<\/b> · 无最新数据/s);
    assert.equal((only5.match(/class="qw /g) || []).length, 2);
  });

  test(file + "：没有 Claude 数据时补一张“无最新数据”的 Claude 占位卡（两行：通用、Fable 5）", () => {
    const cx = [{ id: "codex", label: "Codex", at: NOW, windows: [] }];
    const filled = quotaFill(cx);
    assert.equal(cx.length, 1);                                    // 不改入参
    assert.deepEqual(filled.map((q) => q.id), ["codex", "app"]);
    const html = quotaHtml(quotaSort(filled), NOW);
    assert.match(html, /Claude/);
    assert.equal((html.match(/class="qw (?!sp)/g) || []).length, 2);   // 两行：通用、Fable 5
    assert.match(html, /通用/);
    assert.match(html, /Fable 5/);
    assert.doesNotMatch(html, /class="qw sp"/);                        // 两行齐了，不需要占位行
    assert.match(html, /剩余 —<\/b> · 无最新数据/);
    // 已有 Claude 卡片、没有任何订阅数据、畸形输入：都不补
    const have = [{ id: "cli", label: "Claude" }];
    assert.equal(quotaFill(have), have);
    assert.deepEqual(quotaFill([]), []);
    for (const bad of [undefined, null, {}, "x"]) assert.equal(quotaFill(bad), bad);
  });

  test(file + "：超过 48 小时显示本地的星期 + 时刻", () => {
    const sun = new Date(2026, 11, 13, 21, 17).getTime();            // 2026-12-13 是周日
    assert.equal(new Date(sun).getDay(), 0);
    assert.equal(quotaReset(sun, NOW, false), "周日 21:17 重置");
    assert.equal(quotaReset(sun, NOW, true), "约 周日 21:17 重置");
    assert.equal(quotaReset(new Date(2026, 11, 14, 9, 5).getTime(), NOW, false), "周一 09:05 重置");
    // 6 天以上带日期，免得 10 天后的周六被看成本周六
    assert.equal(quotaReset(new Date(2026, 11, 19, 8, 0).getTime(), NOW, false), "12/19 周六 08:00 重置");
  });

  test(file + "：陈旧快照", () => {
    assert.equal(quotaAge(NOW - 15 * MIN, NOW), "");                  // 恰好 15 分钟不算旧
    assert.equal(quotaAge(NOW - 16 * MIN, NOW), "16 分钟前的数据");
    assert.equal(quotaAge(NOW - 5 * HOUR - 10 * MIN, NOW), "5 小时前的数据");
    assert.equal(quotaAge(NOW - 15 * 24 * HOUR, NOW), "15 天前的数据");
    assert.equal(quotaAge(null, NOW), "");
    assert.equal(quotaAge(NOW + HOUR, NOW), "");                      // 时钟偏差：快照时间在未来
    const fresh = quotaHtml(mk(), NOW), stale = quotaHtml(mk({ at: NOW - 3 * HOUR }), NOW);
    assert.doesNotMatch(fresh, /stale|前的数据/);
    assert.match(stale, /class="qd stale"/);
    assert.match(stale, /3 小时前的数据/);
  });

  test(file + "：null / 缺失字段 / 非法输入不抛错", () => {
    for (const bad of [undefined, null, {}, "x", 5, []]) assert.equal(quotaHtml(bad, NOW), "");
    assert.doesNotThrow(() => quotaHtml([null, 3, "x", {}, { windows: "x" }, { id: "codex", windows: [null, {}, { used: null }] }], NOW));
    const html = quotaHtml(mk({ plan: null }, { used: null, resets_at: null }), NOW);
    assert.match(html, /剩余 —/);
    assert.match(html, /class="qw na"/);
    assert.match(html, /width:0%/);
    assert.doesNotMatch(html, /<small>|title="已用/);
  });

  test(file + "：已用百分比、剩余与颜色等级", () => {
    const html = quotaHtml(mk({ id: "codex" }, { used: 96.2 }), NOW);
    assert.match(html, /class="qw crit"/);
    assert.match(html, /width:96%/);
    assert.match(html, /剩余 4%/);
    assert.match(html, /--qc:var\(--codex\)/);
    assert.match(quotaHtml(mk({}, { used: 85 }), NOW), /class="qw warn"/);
  });

  test(file + "：恶意 label / plan 经 h() 转义", () => {
    const evil = "<script>alert(1)</script>";
    const html = quotaHtml([{ id: 'a"><img src=x>', label: evil, plan: evil, at: NOW,
      windows: [{ key: "k", label: evil, used: 10, resets_at: NOW + HOUR }] }], NOW);
    assert.doesNotMatch(html, /<script|<img/i);
    assert.match(html, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
  });
}
