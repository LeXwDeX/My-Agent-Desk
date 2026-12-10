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

const src = (id, label = id) => ({ id, label, online: 0, working: 0, sessions: 0, agents: 0 });
// lead：status 默认 idle；agents 是子 agent 状态数组
const lead = (s, project, status = "idle", agents = [], extra = {}) => ({ src: s, id: s + "/" + project + "/" + status, project, title: "t", name: "n", status, agents: agents.map((a) => ({ status: a })), ...extra });
const st = (leads, sources = [], hours = 12) => ({ sources, leads, hours });
const cards = (html) => [...html.matchAll(/<div class="ts( on)?" data-key="([^"]*)"[^>]*>[\s\S]*?<b>([^<]*)<\/b><\/div>[\s\S]*?<span class="tsl">执行中<\/span> <b>(\d+)<\/b>[\s\S]*?<span class="tsl">总数量<\/span> <b>(\d+)<\/b><\/span><small>([^<]*)<\/small>/g)]
  .map((m) => ({ on: !!m[1], key: m[2], title: m[3], working: +m[4], total: +m[5], win: m[6] }));
const row = (c) => c.map((x) => [x.title, x.working, x.total]);

test("两个页面的 <tasksum> 段落一致", () => {
  assert.equal(block("index.html"), block("classic.html"));
});

for (const file of ["index.html", "classic.html"]) {
  const { tasksumGroups, tasksumHtml } = load(file);
  const claude = (state) => cards(tasksumHtml(state))[0];

  test(file + "：用户场景——Claude 4 个主会话（plinth 一 idle 一 done、my_agent_desk 一 working 一 done）= 2 个任务 / 1 个执行中", () => {
    const c = claude(st([lead("app", "plinth", "idle"), lead("app", "plinth", "done"), lead("app", "my_agent_desk", "working"), lead("app", "my_agent_desk", "done")],
      [{ ...src("app", "Claude App"), working: 1, sessions: 4 }]));
    assert.deepEqual([c.title, c.working, c.total, c.on], ["Claude 任务", 1, 2, true]);
  });

  test(file + "：没有 leads（或数据非法）时三张固定卡都在，数字为 0", () => {
    for (const bad of [undefined, null, {}, "x", 5, st([]), { leads: "x" }, { leads: [null, 3, "x", {}] }, st([], [src("app"), src("codex")])]) {
      const c = cards(tasksumHtml(bad));
      assert.deepEqual(c.map((x) => x.title), ["Claude 任务", "Antigravity（谷歌）任务", "Codex 任务"]);
      assert.ok(c.every((x) => x.working === 0 && x.total === 0 && !x.on));
    }
  });

  test(file + "：只有子 agent 在工作、主会话 idle 的项目算执行中", () => {
    const c = claude(st([lead("app", "P", "idle", ["done", "working"]), lead("app", "Q", "idle", ["done"])]));
    assert.deepEqual([c.working, c.total], [1, 2]);
  });

  test(file + "：done 会话下仍 working 的子 agent 不算", () => {
    const c = claude(st([lead("app", "P", "done", ["working"]), lead("app", "Q", "stopped", ["working"]), lead("app", "R", "failed", ["working"])]));
    assert.deepEqual([c.working, c.total, c.on], [0, 3, false]);
    // 同项目里一个 done 会话带 working 子 agent、另一个 idle 会话无子 agent：仍不算
    assert.equal(claude(st([lead("app", "P", "done", ["working"]), lead("app", "P", "idle")])).working, 0);
  });

  test(file + "：同一设备同名项目合并，不同设备同名项目分开", () => {
    const same = claude(st([lead("app@A", "P", "idle"), lead("app@A", "P", "working"), lead("cli@A", "P", "done")]));
    assert.deepEqual([same.working, same.total], [1, 1]);
    const diff = claude(st([lead("app@A", "P", "idle"), lead("app@B", "P", "working"), lead("app@B", "P", "done")]));
    assert.deepEqual([diff.working, diff.total], [1, 2]);
    // 没有设备后缀 = 空设备名，与带后缀的分开
    assert.equal(claude(st([lead("app", "P"), lead("app@A", "P")])).total, 2);
  });

  test(file + "：项目名取 project，缺省退到 title、name、“未命名”", () => {
    const c = claude(st([lead("app", "", "idle", [], { title: "T" }), lead("app", "", "idle", [], { title: "T" }), lead("app", "", "idle", [], { title: "", name: "N" }),
      lead("app", "", "idle", [], { title: "", name: "" }), lead("app", "", "idle", [], { title: "", name: "" })]));
    assert.equal(c.total, 3);
  });

  test(file + "：app 与 cli 合并到 Claude 卡；平台内去重，不跨平台去重", () => {
    const c = cards(tasksumHtml(st([lead("app", "P", "working"), lead("cli", "P", "idle"), lead("cli", "Q", "idle"), lead("agy", "P", "working"), lead("codex", "P", "idle"), lead("codex", "P", "done")])));
    assert.deepEqual(row(c), [["Claude 任务", 1, 2], ["Antigravity（谷歌）任务", 1, 1], ["Codex 任务", 0, 1]]);
    // app 与 cli 的同名项目在 Claude 卡内是同一个项目
    assert.deepEqual(row(cards(tasksumHtml(st([lead("app", "P", "idle"), lead("cli", "P", "idle", ["working"])])))).slice(0, 1), [["Claude 任务", 1, 1]]);
  });

  test(file + "：其它档位有 lead 才出卡，标题用 sources 里的 label，多设备去掉 · 设备名", () => {
    assert.equal(cards(tasksumHtml(st([], [src("ds", "claude-ds")]))).length, 3);
    const c = cards(tasksumHtml(st([lead("ds@A", "P"), lead("ds@B", "P", "working"), lead("qwen", "Q", "idle", ["working"]), lead("mine", "Z", "done")],
      [src("ds@A", "claude-ds · A"), src("ds@B", "claude-ds · B"), src("qwen", "claude-qwen"), src("mine", "自定义")])));
    assert.deepEqual(row(c.slice(3)), [["claude-ds", 1, 2], ["claude-qwen", 1, 1], ["自定义", 0, 1]]);
    // sources 里没有这个档位时标题退回基础 id
    assert.deepEqual(cards(tasksumHtml(st([lead("zz@A", "P")]))).slice(3).map((x) => x.title), ["zz"]);
  });

  test(file + "：执行中为 0 用淡色（无 on 类），大于 0 才强调", () => {
    const html = tasksumHtml(st([lead("app", "P"), lead("codex", "P", "working")]));
    assert.deepEqual(cards(html).map((x) => x.on), [false, false, true]);
    assert.match(html, /\.?class="ts on" data-key="codex"/);
  });

  test(file + "：统计窗口来自 hours，缺省 12；悬停说明如实描述口径", () => {
    for (const [hours, want] of [[12, "近 12 小时"], [24, "近 24 小时"], [0.5, "近 0.5 小时"], [undefined, "近 12 小时"], [null, "近 12 小时"], [0, "近 12 小时"], [-3, "近 12 小时"], ["x", "近 12 小时"]]) {
      assert.ok(cards(tasksumHtml(st([], [], hours))).every((x) => x.win === want), String(hours));
    }
    const html = tasksumHtml(st([], [], 6));
    assert.match(html, /任务 = 项目（同一设备上同名项目的会话合并）/);
    assert.match(html, /执行中 = 有会话或子 agent 正在工作的项目数/);
    assert.match(html, /总数量 = 近 6 小时内的项目数/);
  });

  test(file + "：非法字段不抛错", () => {
    assert.doesNotThrow(() => tasksumHtml({ sources: [null, 3, { id: 7 }], leads: [null, 3, "x", {}, { src: 7 }, { src: "app", agents: "x", status: "idle" }, { src: "app", agents: [null, 3], status: "idle" }] }));
    const c = cards(tasksumHtml({ leads: [{ src: "app", status: "working", agents: null }, { src: "codex", status: "idle", agents: [null, { status: "working" }] }] }));
    assert.deepEqual(row(c), [["Claude 任务", 1, 1], ["Antigravity（谷歌）任务", 0, 0], ["Codex 任务", 1, 1]]);
  });

  test(file + "：外来文本（label、project）被转义", () => {
    const evil = "<script>alert(1)</script>";
    const html = tasksumHtml(st([lead('x"><img src=x>', evil, "working"), lead("app", evil, "working")], [{ id: 'x"><img src=x>', label: evil }]));
    assert.doesNotMatch(html, /<script|<img/i);
    assert.match(html, /&lt;script&gt;alert\(1\)&lt;\/script&gt;/);
    assert.deepEqual(tasksumGroups(st([lead("ds", evil)], [{ id: "ds", label: evil }])).slice(3).map((g) => g.title), [evil]);
    assert.equal(claude(st([lead("app", evil, "working")])).total, 1);   // project 里的脚本文本只用于去重，不会进 HTML
  });
}
