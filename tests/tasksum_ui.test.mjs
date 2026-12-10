// 任务统计面板前端单测：从 index.html / classic.html 抽出 <tasksum> 段落，验证分组、计数、窗口文案与转义。
// 运行：node --test tests/*.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const read = (file) => readFileSync(new URL("../" + file, import.meta.url), "utf8");
const block = (file) => {
  const m = read(file).match(/\/\/ <tasksum>[^\n]*\n([\s\S]*?)\/\/ <\/tasksum>/);
  assert.ok(m, file + " 里找不到 <tasksum> 段落");
  return m[0];
};
const load = (file) => {
  // h() 取页面里真正在用的那一份，保证“经 h() 转义”测的是页面代码；sCol 用同样规则的桩
  const hm = read(file).match(/function h\(s\)\{[^\n]*\}|const h = s => [^\n]*;/);
  assert.ok(hm, file + " 里找不到 h()");
  const sCol = (id) => "var(--" + String(id || "").split("@")[0] + ")";
  return new Function(hm[0] + "\nconst sCol=" + sCol.toString() + ";\n" + block(file) + "\nreturn {tasksumGroups,tasksumHtml};")();
};

const src = (id, working, sessions, label = id) => ({ id, label, online: 0, working, sessions, agents: 0 });
const cards = (html) => [...html.matchAll(/<div class="ts( on)?" data-key="([^"]*)"[^>]*>[\s\S]*?<b>([^<]*)<\/b><\/div>[\s\S]*?<span class="tsl">执行中<\/span> <b>(\d+)<\/b>[\s\S]*?<span class="tsl">总数量<\/span> <b>(\d+)<\/b><\/span><small>([^<]*)<\/small>/g)]
  .map((m) => ({ on: !!m[1], key: m[2], title: m[3], working: +m[4], total: +m[5], win: m[6] }));

test("两个页面的 <tasksum> 段落一致", () => {
  assert.equal(block("index.html"), block("classic.html"));
});

for (const file of ["index.html", "classic.html"]) {
  const { tasksumGroups, tasksumHtml } = load(file);

  test(file + "：没有任何数据时三个平台的卡片也在，数字为 0", () => {
    for (const bad of [undefined, null, [], {}, "x", 5]) {
      const c = cards(tasksumHtml(bad, 12));
      assert.deepEqual(c.map((x) => x.title), ["Claude 任务", "Antigravity（谷歌）任务", "Codex 任务"]);
      assert.ok(c.every((x) => x.working === 0 && x.total === 0 && !x.on));
    }
  });

  test(file + "：Claude = app + cli，Antigravity = agy，Codex = codex，其它档位不并入", () => {
    const c = cards(tasksumHtml([src("app", 1, 3), src("cli", 2, 4), src("agy", 0, 5), src("codex", 3, 7), src("ds", 0, 0), src("qwen", 0, 0)], 12));
    assert.deepEqual(c.map((x) => [x.title, x.working, x.total, x.on]), [
      ["Claude 任务", 3, 7, true], ["Antigravity（谷歌）任务", 0, 5, false], ["Codex 任务", 3, 7, true]]);
  });

  test(file + "：其它档位只在有会话或有在工作的任务时才出现，标题用 label", () => {
    assert.equal(cards(tasksumHtml([src("ds", 0, 0, "claude-ds")], 12)).length, 3);
    const c = cards(tasksumHtml([src("ds", 0, 2, "claude-ds"), src("qwen", 1, 0, "claude-qwen"), src("mine", 0, 0, "自定义")], 12));
    assert.deepEqual(c.slice(3).map((x) => [x.title, x.working, x.total, x.on]), [["claude-ds", 0, 2, false], ["claude-qwen", 1, 0, true]]);
  });

  test(file + "：hub 多设备按去掉 @设备 后缀的基础 id 累加，自定义档位标题去掉 · 设备名", () => {
    const c = cards(tasksumHtml([
      src("app@A", 1, 2, "Claude App · A"), src("cli@A", 0, 1, "claude · A"), src("app@B", 2, 5, "Claude App · B"),
      src("codex@A", 1, 1, "Codex · A"), src("codex@B", 0, 4, "Codex · B"), src("agy@B", 0, 2, "Antigravity · B"),
      src("ds@A", 0, 1, "claude-ds · A"), src("ds@B", 1, 3, "claude-ds · B")], 12));
    assert.deepEqual(c.map((x) => [x.title, x.working, x.total]), [
      ["Claude 任务", 3, 8], ["Antigravity（谷歌）任务", 0, 2], ["Codex 任务", 1, 5], ["claude-ds", 1, 4]]);
  });

  test(file + "：执行中为 0 用淡色（无 on 类），大于 0 才强调", () => {
    const html = tasksumHtml([src("app", 0, 3), src("codex", 2, 2)], 12);
    const c = cards(html);
    assert.deepEqual(c.map((x) => x.on), [false, false, true]);
    assert.match(html, /\.?class="ts on" data-key="codex"/);
  });

  test(file + "：统计窗口来自 hours，缺省 12", () => {
    for (const [hours, want] of [[12, "近 12 小时"], [24, "近 24 小时"], [0.5, "近 0.5 小时"], [undefined, "近 12 小时"], [null, "近 12 小时"], [0, "近 12 小时"], [-3, "近 12 小时"], ["x", "近 12 小时"]]) {
      assert.ok(cards(tasksumHtml([], hours)).every((x) => x.win === want), String(hours));
    }
    assert.match(tasksumHtml([], 6), /近 6 小时内的任务数/);
  });

  test(file + "：非法字段不抛错，数字按 0 计", () => {
    assert.doesNotThrow(() => tasksumHtml([null, 3, "x", {}, { id: 7 }, { id: "codex", working: "5", sessions: NaN }, { id: "app", working: -2, sessions: Infinity }], 12));
    const c = cards(tasksumHtml([{ id: "codex", working: "5", sessions: NaN }, { id: "app", working: -2, sessions: Infinity }, { id: "agy", working: 1.9, sessions: 2.2 }], 12));
    assert.deepEqual(c.map((x) => [x.working, x.total]), [[0, 0], [1, 2], [0, 0]]);
  });

  test(file + "：恶意 label 经 h() 转义", () => {
    const evil = "<script>alert(1)</script>";
    const html = tasksumHtml([{ id: 'x"><img src=x>', label: evil, working: 1, sessions: 1 }], 12);
    assert.doesNotMatch(html, /<script|<img/i);
    assert.match(html, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
    assert.deepEqual(tasksumGroups([{ id: "ds", label: evil, sessions: 1 }]).slice(3).map((g) => g.title), [evil]);
  });
}
