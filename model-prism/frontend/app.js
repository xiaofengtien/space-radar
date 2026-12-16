(() => {
  "use strict";

  const invoke = (cmd, args = {}) => window.__TAURI__.core.invoke(cmd, args);
  const listen = (evt, cb) => window.__TAURI__.event.listen(evt, cb);
  const $ = (id) => document.getElementById(id);

  // 商用加固：禁止右键审查与 DevTools 快捷键
  document.addEventListener("contextmenu", (e) => {
    if (!e.target.closest("input, select, pre, .console")) e.preventDefault();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      closeDrawer();
      $("profile-overlay").classList.remove("open");
      if (state.license?.authorized) $("auth-overlay").classList.remove("open");
    }
    if (
      e.key === "F12" ||
      ((e.metaKey || e.ctrlKey) && e.shiftKey && e.key.toLowerCase() === "i") ||
      (e.metaKey && e.altKey && e.key.toLowerCase() === "i")
    ) {
      e.preventDefault();
    }
  });

  const state = {
    activeTab: "monitor",
    license: null,
    profiles: [],
    models: [],
    selected: new Set(),
    ownerFilter: "ALL",
    monitorCards: new Map(),
    monitorOrder: [],
    rows: new Map(),
    rowOrder: [],
    details: {},
    sortCol: null,
    sortDesc: false,
    running: false,
    hasReport: false,
    currentDetail: null,
    currentDetailModel: null,
    autoSec: 0,
    countdown: 0,
    timerId: null,
  };

  function toast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.add("show");
    clearTimeout(toast._t);
    toast._t = setTimeout(() => el.classList.remove("show"), 2600);
  }

  function esc(s) {
    return String(s ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function switchTab(tab) {
    state.activeTab = tab;
    $("tab-monitor").classList.toggle("active", tab === "monitor");
    $("tab-audit").classList.toggle("active", tab === "audit");
    $("panel-monitor").classList.toggle("active", tab === "monitor");
    $("panel-audit").classList.toggle("active", tab === "audit");
  }

  // ---------- 授权门禁渲染 ----------

  function applyLicenseStatus(lic, forceOpen = false) {
    state.license = lic;
    $("auth-machine").textContent = lic.machine || "----";
    const pill = $("btn-lic-status");
    const overlay = $("auth-overlay");
    const infoBox = $("auth-active-info");
    const msgEl = $("auth-msg");

    if (lic.authorized) {
      const exp = lic.state?.expires || "已激活";
      pill.textContent = lic.offline_grace ? `Pro · 离线宽限` : `✓ Pro · ${exp}`;
      pill.className = `lic-pill ${lic.offline_grace ? "warn" : "ok"}`;
      infoBox.style.display = "block";
      infoBox.innerHTML = `已激活产品：<strong>${esc(lic.state?.product_name || "棱镜 ModelPrism")}</strong><br>卡密：<code>${esc(lic.state?.card || "")}</code> · 有效期：${esc(exp)}`;
      $("btn-logout-lic").style.display = "inline-flex";
      $("btn-close-auth").style.display = "inline-flex";
      msgEl.textContent = lic.msg || "授权有效";
      msgEl.className = "auth-msg ok";
      if (!forceOpen) overlay.classList.remove("open");
    } else {
      pill.textContent = "未激活";
      pill.className = "lic-pill";
      infoBox.style.display = "none";
      $("btn-logout-lic").style.display = "none";
      $("btn-close-auth").style.display = "none";
      msgEl.textContent = lic.msg || "请输入卡密激活";
      msgEl.className = lic.msg && lic.msg !== "请输入卡密激活" ? "auth-msg err" : "auth-msg";
      overlay.classList.add("open");
    }
  }

  async function doActivate() {
    const raw = $("auth-card-input").value.trim();
    if (!raw) {
      $("auth-msg").textContent = "请输入授权卡密";
      $("auth-msg").className = "auth-msg err";
      return;
    }
    const btn = $("btn-activate");
    btn.disabled = true;
    btn.textContent = "联网验证中…";
    $("auth-msg").textContent = "正在连接 auth.aaron2025.xyz 校验卡密…";
    $("auth-msg").className = "auth-msg";
    try {
      const st = await invoke("activate_license", { card: raw });
      applyLicenseStatus(st, false);
      if (st.authorized) {
        $("auth-card-input").value = "";
        toast("激活成功，欢迎使用 棱镜 ModelPrism Pro");
      }
    } catch (e) {
      $("auth-msg").textContent = String(e);
      $("auth-msg").className = "auth-msg err";
    } finally {
      btn.disabled = false;
      btn.textContent = "立即激活";
    }
  }

  // ---------- 多站点 Profile 管理 ----------

  function renderProfiles() {
    const sel = $("profile-select");
    const cur = sel.value;
    sel.innerHTML = '<option value="">-- 站点方案 (' + state.profiles.length + ') --</option>' +
      state.profiles.map((p) => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join("");
    if (state.profiles.some((p) => p.id === cur)) sel.value = cur;
  }

  async function loadProfiles() {
    try {
      state.profiles = await invoke("list_profiles");
      renderProfiles();
    } catch (_) {}
  }

  function applyProfileById(id) {
    const p = state.profiles.find((x) => x.id === id);
    if (!p) return;
    $("base-url").value = p.base_url || "";
    $("api-key").value = p.api_key || "";
    $("proxy-url").value = p.proxy || "";
    savePrefs();
    invoke("load_station_cards", { baseUrl: p.base_url || "" }).catch(() => {});
    toast(`已切换至站点：${p.name}`);
  }

  async function saveCurrentProfile() {
    const name = $("profile-name-input").value.trim();
    const base_url = $("base-url").value.trim();
    const api_key = $("api-key").value.trim();
    const proxy = $("proxy-url").value.trim() || null;
    if (!name) return toast("请输入站点名称");
    if (!base_url) return toast("Base URL 不能为空");
    const existing = state.profiles.find((p) => p.name === name);
    const id = existing ? existing.id : `pf_${Date.now()}`;
    try {
      state.profiles = await invoke("save_profile", {
        profile: { id, name, base_url, api_key, proxy, note: "" },
      });
      renderProfiles();
      $("profile-select").value = id;
      $("profile-overlay").classList.remove("open");
      toast(`已保存站点方案：${name}`);
    } catch (e) {
      toast(String(e));
    }
  }

  async function deleteCurrentProfile() {
    const id = $("profile-select").value;
    if (!id) return toast("请先在下拉框选择一个已存站点");
    try {
      state.profiles = await invoke("delete_profile", { id });
      renderProfiles();
      toast("已删除该站点方案");
    } catch (e) {
      toast(String(e));
    }
  }

  // ---------- 本地偏好 ----------

  function loadPrefs() {
    try {
      const url = localStorage.getItem("mp_base_url") || localStorage.getItem("rp_base_url");
      if (url) $("base-url").value = url;
      const proxy = localStorage.getItem("mp_proxy_url") || localStorage.getItem("rp_proxy_url");
      if (proxy) $("proxy-url").value = proxy;
      const rem = (localStorage.getItem("mp_rem_key") || localStorage.getItem("rp_rem_key")) === "1";
      $("remember-key").checked = rem;
      if (rem) {
        const k = localStorage.getItem("mp_api_key") || localStorage.getItem("rp_api_key");
        if (k) $("api-key").value = k;
      }
    } catch (_) {}
  }

  function savePrefs() {
    try {
      localStorage.setItem("mp_base_url", $("base-url").value.trim());
      localStorage.setItem("mp_proxy_url", $("proxy-url").value.trim());
      const rem = $("remember-key").checked;
      localStorage.setItem("mp_rem_key", rem ? "1" : "0");
      if (rem) localStorage.setItem("mp_api_key", $("api-key").value.trim());
      else localStorage.removeItem("mp_api_key");
    } catch (_) {}
  }

  function toggleKey() {
    const el = $("api-key");
    el.type = el.type === "password" ? "text" : "password";
  }

  function getConn() {
    savePrefs();
    const base_url = $("base-url").value.trim();
    const api_key = $("api-key").value.trim();
    if (!base_url || !api_key) {
      toast("请先填写 Base URL 和 API Key");
      return null;
    }
    return {
      base_url,
      api_key,
      proxy: $("proxy-url").value.trim() || null,
      timeout: Number($("p-to").value) || 45,
      conc: Number($("p-conc").value) || 10,
      total: Number($("p-req").value) || 20,
      top: Number($("p-top").value) || 5,
      cost: $("p-cost").checked,
    };
  }

  async function callCmd(cmd, params) {
    try {
      return await invoke(cmd, params ? { params } : {});
    } catch (err) {
      const msg = String(err);
      toast(msg);
      appendLog({ ts: new Date().toTimeString().slice(0, 8), text: `[调用失败 ${cmd}] ${msg}`, tone: "fail" });
      if (msg.includes("未激活") || msg.includes("授权")) {
        $("auth-overlay").classList.add("open");
      }
      return null;
    }
  }

  function runModels() { const c = getConn(); if (c) callCmd("run_models", c); }

  function runAvail(silent = false) {
    const c = getConn(); if (!c) return;
    let models = getSelectedList();
    if (!models.length && state.models.length) {
      models = state.models.slice(0, 6).map((m) => m.id);
    }
    if (!models.length) {
      if (!silent) toast("请先点击「① 拉模型」并勾选模型");
      return;
    }
    if (!silent) switchTab("monitor");
    callCmd("run_avail", { ...c, models });
  }

  function runConcurrent() {
    const c = getConn(); if (!c) return;
    const models = getSelectedList();
    if (!models.length) return toast("请先在左侧勾选要压测的模型");
    switchTab("audit");
    callCmd("run_concurrent", { ...c, models });
  }

  function runCompare() {
    const c = getConn(); if (!c) return;
    const models = getSelectedList();
    if (!models.length) return toast("请先在左侧勾选要对比的模型");
    switchTab("audit");
    callCmd("run_compare", { ...c, models });
  }

  function runFull(explicitModel = null) {
    const c = getConn(); if (!c) return;
    const models = explicitModel ? [explicitModel] : getSelectedList();
    if (!models.length) return toast("请先在左侧勾选至少一个模型");
    switchTab("audit");
    callCmd("run_full", { ...c, models });
  }

  function updateAutoRefresh() {
    if (state.timerId) { clearInterval(state.timerId); state.timerId = null; }
    state.autoSec = Number($("auto-interval").value) || 0;
    state.countdown = state.autoSec;
    renderCountdown();
    if (state.autoSec <= 0) return;

    state.timerId = setInterval(() => {
      if (state.running || !state.license?.authorized) return;
      state.countdown -= 1;
      if (state.countdown <= 0) {
        state.countdown = state.autoSec;
        runAvail(true);
      }
      renderCountdown();
    }, 1000);
  }

  function renderCountdown() {
    $("countdown-txt").textContent = state.autoSec > 0 ? `${state.countdown}s` : "";
    document.querySelectorAll("[data-card-refresh]").forEach((node) => {
      node.textContent = state.autoSec > 0 ? `${state.countdown}S 后刷新` : node.dataset.lastTs || "手动刷新";
    });
  }

  async function exportFile(format) {
    try {
      const saved = await invoke("export_report", { format });
      if (saved) toast(`已保存: ${saved}`);
    } catch (err) {
      toast(String(err));
    }
  }

  function getSelectedList() {
    return state.models.map((m) => m.id).filter((id) => state.selected.has(id));
  }

  function getVisibleModels() {
    const q = $("model-search").value.trim().toLowerCase();
    return state.models.filter((m) => {
      if (state.ownerFilter !== "ALL" && m.owned_by !== state.ownerFilter) return false;
      if (!q) return true;
      return m.id.toLowerCase().includes(q) || m.owned_by.toLowerCase().includes(q);
    });
  }

  function renderOwnerChips() {
    const counts = {};
    for (const m of state.models) counts[m.owned_by] = (counts[m.owned_by] || 0) + 1;
    const topOwners = Object.entries(counts).sort((a, b) => b[1] - a[1]).slice(0, 8);
    const box = $("owner-chips");
    if (!topOwners.length) { box.innerHTML = ""; return; }
    box.innerHTML = [["ALL", state.models.length], ...topOwners].map(([o, cnt]) => {
      const label = o === "ALL" ? `全部(${cnt})` : `${o}(${cnt})`;
      return `<span class="chip${state.ownerFilter === o ? " active" : ""}" data-owner="${esc(o)}">${esc(label)}</span>`;
    }).join("");
  }

  function renderModels() {
    const list = getVisibleModels();
    $("model-count").textContent = `已选 ${state.selected.size} / ${state.models.length}`;
    const box = $("model-list");
    if (!state.models.length) {
      box.innerHTML = '<div class="empty-state">填写 URL 与 Key<br>点击「① 拉模型」加载列表</div>';
      return;
    }
    if (!list.length) {
      box.innerHTML = '<div class="empty-state">没有匹配的模型</div>';
      return;
    }
    box.innerHTML = list.map((m) => {
      const ck = state.selected.has(m.id);
      return `<label class="model-item${ck ? " checked" : ""}">
        <input type="checkbox" data-model-id="${esc(m.id)}" ${ck ? "checked" : ""}>
        <span class="model-name" title="${esc(m.id)} (${esc(m.owned_by)})">${esc(m.id)}</span>
      </label>`;
    }).join("");
  }

  // ---------- 连通监控卡片墙 ----------

  function vendorIconSvg(vendor) {
    const v = String(vendor || "").toLowerCase();
    if (v === "openai") return { cls: "v-openai", svg: '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8"><circle cx="12" cy="12" r="9"/><path d="M12 3a6 6 0 0 1 5.2 9M21 12a6 6 0 0 1-9 5.2M12 21a6 6 0 0 1-5.2-9M3 12a6 6 0 0 1 9-5.2"/></svg>' };
    if (v === "anthropic") return { cls: "v-anthropic", svg: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 4 4 20h3.5l1.6-3.5h5.8L16.5 20H20L12 4zm-1.4 9.5L12 10l1.4 3.5h-2.8z"/></svg>' };
    if (v === "google") return { cls: "v-google", svg: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M12 2l2.6 7.4L22 12l-7.4 2.6L12 22l-2.6-7.4L2 12l7.4-2.6L12 2z"/></svg>' };
    if (v === "deepseek") return { cls: "v-deepseek", svg: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="M3 12c3-5 6-5 9 0s6 5 9 0"/><path d="M3 17c3-5 6-5 9 0s6 5 9 0" opacity="0.55"/></svg>' };
    if (v === "qwen") return { cls: "v-qwen", svg: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="12 3 21 8.5 21 15.5 12 21 3 15.5 3 8.5 12 3"/></svg>' };
    return { cls: "", svg: '<svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><polygon points="12 3 3 19 21 19 12 3"/></svg>' };
  }

  function renderHeartbeatBars(history) {
    const TOTAL = 60;
    const pts = (history || []).slice(-TOTAL);
    const padCount = Math.max(0, TOTAL - pts.length);
    const maxMs = Math.max(1500, ...pts.map((p) => p.ttft_ms || p.chat_ms || 0));

    let html = "";
    for (let i = 0; i < padCount; i++) html += '<div class="hb-slot"><span class="hb-dot"></span></div>';
    for (const p of pts) {
      const val = p.ttft_ms || p.chat_ms || 400;
      const ratio = p.status === "fail" ? 0.55 : Math.min(1, Math.max(0.28, val / maxMs));
      const hPct = Math.round(ratio * 100);
      const stTxt = p.status === "ok" ? "正常" : (p.status === "slow" ? "慢响/抖动" : (p.status === "mixed" ? "响应模型不符" : "失败/超时"));
      const tip = [
        p.ts,
        p.ttft_ms != null ? `TTFT ${p.ttft_ms}ms` : `耗时 ${p.chat_ms}ms`,
        p.tps != null ? `${p.tps} tok/s` : null,
        p.ping_ms != null ? `PING ${p.ping_ms}ms` : null,
        stTxt,
        p.resp_model ? `实际=${p.resp_model}` : null,
        p.error ? `错误=${p.error}` : null,
      ].filter(Boolean).join(" · ");
      html += `<div class="hb-slot" title="${esc(tip)}"><span class="hb-bar ${esc(p.status)}" style="height:${hPct}%"></span></div>`;
    }
    return html;
  }

  function updateGlobalOpBadge(cards) {
    const probed = cards.filter((c) => c.status !== "idle");
    const badge = $("op-badge"), dot = $("op-dot"), txt = $("op-text");
    if (!probed.length) { badge.className = "op-badge"; dot.className = "dot"; txt.textContent = "STANDBY"; return; }
    const failOrMixed = probed.filter((c) => c.status === "fail" || c.status === "mixed").length;
    const slow = probed.filter((c) => c.status === "slow").length;
    if (failOrMixed === probed.length) { badge.className = "op-badge fail"; dot.className = "dot fail"; txt.textContent = "OUTAGE"; }
    else if (failOrMixed > 0 || slow > 0) { badge.className = "op-badge warn"; dot.className = "dot warn"; txt.textContent = "DEGRADED"; }
    else { badge.className = "op-badge ok"; dot.className = "dot ok"; txt.textContent = "OPERATIONAL"; }
  }

  function renderMonitorGrid() {
    const grid = $("monitor-grid");
    let cards = state.monitorOrder.map((id) => state.monitorCards.get(id)).filter(Boolean);
    if (state.selected.size > 0) {
      const selCards = cards.filter((c) => state.selected.has(c.model) || c.history.length > 0);
      if (selCards.length) cards = selCards;
    }
    updateGlobalOpBadge(cards);
    const hasAnyData = cards.some((c) => c.history.length > 0) || state.rowOrder.length > 0;
    $("btn-html").disabled = state.running || !hasAnyData;

    if (!cards.length) {
      grid.innerHTML = `<div class="empty-state" style="grid-column:1/-1;padding:64px 20px;">
        点击 <strong>① 拉模型</strong> 后点击 <strong>② 连通测速</strong><br>
        实时展示每个模型的 <strong>首字 TTFT</strong>、<strong>吐字速度 tok/s</strong>、<strong>端点 PING</strong> 与 <strong>近 60 次心跳柱状图</strong>
      </div>`;
      return;
    }

    grid.innerHTML = cards.map((c) => {
      const ico = vendorIconSvg(c.vendor);
      const ttftVal = c.ttft_ms != null ? c.ttft_ms : c.chat_ms;
      const ttftTxt = ttftVal != null ? `${ttftVal}<span class="metric-unit">ms</span>` : `--`;
      const tpsTxt = c.tps != null ? `${c.tps.toFixed(1)}<span class="metric-unit">t/s</span>` : `--`;
      const pingTxt = c.ping_ms != null ? `${c.ping_ms}<span class="metric-unit">ms</span>` : `--`;
      let pctCls = "idle", pctHtml = "--";
      if (c.avail_pct != null) {
        pctCls = c.avail_pct >= 90 ? "ok" : (c.avail_pct >= 70 ? "warn" : "fail");
        pctHtml = `${c.avail_pct.toFixed(2)}<small>%</small>`;
      }
      const subWarn = c.status === "mixed" || c.status === "fail";
      const subText = c.status === "mixed"
        ? `⚠ 实际: ${c.resp_model || "不符"}`
        : (c.status === "fail" ? (c.last_error || "请求失败") : (c.resp_model || c.model));
      const lastTs = c.history.length ? c.history[c.history.length - 1].ts.slice(-8) : "待探测";
      const refreshRight = state.autoSec > 0 ? `${state.countdown}S 后刷新` : lastTs;

      return `<article class="mcard st-${esc(c.status)}" data-card-model="${esc(c.model)}">
        <div class="mcard-head">
          <div class="mcard-id">
            <div class="vendor-ico ${ico.cls}">${ico.svg}</div>
            <div class="mcard-title-wrap">
              <div class="mcard-name" title="${esc(c.model)}">${esc(c.model)}</div>
              <div class="mcard-meta">
                <span class="vtag">${esc(c.vendor)}</span>
                <span class="mcard-sub${subWarn ? " warn" : ""}" title="${esc(subText)}">${esc(subText)}</span>
              </div>
            </div>
          </div>
          <span class="st-badge ${esc(c.status)}">${esc(c.status_label)}</span>
        </div>

        <div class="metric-tri">
          <div class="metric-box" title="首字响应延迟 (Time To First Token)">
            <div class="metric-lbl">⚡ 首字 TTFT</div>
            <div class="metric-num">${ttftTxt}</div>
          </div>
          <div class="metric-box" title="流式生成吐字速度 (Tokens/sec)">
            <div class="metric-lbl">🚀 吐字速度</div>
            <div class="metric-num">${tpsTxt}</div>
          </div>
          <div class="metric-box" title="中转站端点网络 RTT">
            <div class="metric-lbl">🌐 端点 PING</div>
            <div class="metric-num">${pingTxt}</div>
          </div>
        </div>

        <div class="mcard-divider"></div>

        <div class="avail-row">
          <span class="avail-lbl">可用性 · 近 ${c.history.length || 0} 次</span>
          <span class="avail-pct ${pctCls}">${pctHtml}</span>
        </div>

        <div class="hb-wrap">
          <div class="hb-head">
            <span>近 60 次记录</span>
            <span data-card-refresh="1" data-last-ts="${esc(lastTs)}">${esc(refreshRight)}</span>
          </div>
          <div class="hb-bars">${renderHeartbeatBars(c.history)}</div>
          <div class="hb-axis"><span>PAST</span><span>NOW</span></div>
        </div>
      </article>`;
    }).join("");
  }

  // ---------- 深度评测表 ----------

  function parseNum(v) {
    const c = String(v ?? "").replace(/[^0-9.\-]/g, "");
    if (!c || c === "-" || c === ".") return null;
    const n = Number(c); return Number.isNaN(n) ? null : n;
  }

  function sortBy(col) {
    if (state.sortCol === col) state.sortDesc = !state.sortDesc;
    else { state.sortCol = col; state.sortDesc = false; }
    document.querySelectorAll("[data-sort]").forEach((el) => {
      el.textContent = el.dataset.sort === col ? (state.sortDesc ? "▼" : "▲") : "";
    });
    renderTable();
  }

  function renderAvailCell(v) {
    if (v === "✓") return '<span class="pill pill-ok">✓</span>';
    if (v === "✗") return '<span class="pill pill-fail">✗</span>';
    if (v === "测试中") return '<span class="pill pill-warn">测中…</span>';
    if (String(v).includes("/")) {
      const [a, b] = String(v).split("/").map(Number);
      return `<span class="pill ${a === b ? "pill-ok" : (a > 0 ? "pill-warn" : "pill-fail")}">${esc(v)}</span>`;
    }
    return esc(v);
  }

  function renderWarnOrPlain(v) {
    return String(v).startsWith("⚠") ? `<span class="pill pill-fail">${esc(v)}</span>` : esc(v);
  }

  function renderMultCell(v) {
    const s = String(v || "-");
    if (s === "-" || s === "" || s === "无对照价") return `<span style="color:var(--dim)">${esc(s || "-")}</span>`;
    if (s.includes("🚨") || s.includes("⚠") || s.includes("阴阳") || s.includes("加倍") || s.includes("虚标")) {
      return `<span class="pill pill-fail">${esc(s)}</span>`;
    }
    if (s.includes("优惠")) return `<span class="pill pill-ok">${esc(s)}</span>`;
    if (s.includes("原价") || s.includes("微差") || s.startsWith("实 ") || s.startsWith("标 ") || s.startsWith("按次") || s.startsWith("Tok ")) {
      return `<span class="pill pill-accent">${esc(s)}</span>`;
    }
    return esc(s);
  }

  function renderScoreCell(v) {
    if (v === "-" || v === "") return '<span style="color:var(--dim)">-</span>';
    const n = parseNum(v);
    if (n === null) return esc(v);
    return `<span class="pill ${n >= 80 ? "pill-ok" : (n >= 50 ? "pill-warn" : "pill-fail")}">${esc(v)}</span>`;
  }

  function renderPurityCell(v) {
    const s = String(v || "-");
    if (s === "-" || s === "") return '<span style="color:var(--dim)">-</span>';
    if (s.includes("🚨") || s.includes("掺水")) return `<span class="pill pill-fail">${esc(s)}</span>`;
    if (s.includes("⚠") || s.includes("阉割")) return `<span class="pill pill-warn">${esc(s)}</span>`;
    if (s.includes("💎") || s.includes("满血")) return `<span class="pill pill-ok">${esc(s)}</span>`;
    if (s.includes("⚡") || s.includes("较纯")) return `<span class="pill pill-accent">${esc(s)}</span>`;
    return `<span style="color:var(--dim)">${esc(s)}</span>`;
  }

  function renderCacheCell(v) {
    const s = String(v || "-");
    if (s === "-" || s === "") return '<span style="color:var(--dim)">-</span>';
    if (s.startsWith("✓")) return `<span class="pill pill-ok">${esc(s)}</span>`;
    if (s.startsWith("⚡")) return `<span class="pill pill-accent">${esc(s)}</span>`;
    if (s.startsWith("✗") || s === "ERR") return `<span class="pill pill-warn">${esc(s)}</span>`;
    return `<span style="color:var(--dim)">${esc(s)}</span>`;
  }

  function renderPelicanCell(v, score) {
    const s = String(v || "-");
    if (s === "-" || s === "") return '<span style="color:var(--dim)">-</span>';
    if (s.includes("✗") || s.includes("ERR")) return `<span class="pill pill-fail">${esc(s)}</span>`;
    if (score != null) {
      const cls = score >= 85 ? "pill-ok" : (score >= 65 ? "pill-accent" : (score >= 40 ? "pill-warn" : "pill-fail"));
      return `<span class="pill ${cls}">${esc(s)}</span>`;
    }
    return `<span style="color:var(--dim)">${esc(s)}</span>`;
  }

  function renderTable() {
    const tbody = $("result-tbody");
    let arr = state.rowOrder.map((id) => state.rows.get(id)).filter(Boolean);
    $("btn-csv").disabled = arr.length === 0 || state.running;
    const hasAnyData = state.monitorOrder.some((id) => (state.monitorCards.get(id)?.history?.length || 0) > 0) || arr.length > 0;
    $("btn-html").disabled = state.running || !hasAnyData;

    if (!arr.length) {
      tbody.innerHTML = '<tr><td colspan="13" style="text-align:center;padding:42px;color:var(--dim);">暂无检测结果</td></tr>';
      return;
    }
    if (state.sortCol) {
      const c = state.sortCol, d = state.sortDesc ? -1 : 1;
      arr.sort((a, b) => {
        if (c === "purity") return ((a.purity_score ?? -1) - (b.purity_score ?? -1)) * d;
        if (c === "cache_hit") return ((a.cache_hit_pct ?? -1) - (b.cache_hit_pct ?? -1)) * d;
        if (c === "pelican") return ((a.pelican_score ?? -1) - (b.pelican_score ?? -1)) * d;
        const na = parseNum(a[c]), nb = parseNum(b[c]);
        if (na !== null && nb !== null) return (na - nb) * d;
        if (na !== null) return -1 * d;
        if (nb !== null) return 1 * d;
        return String(a[c] || "").localeCompare(String(b[c] || "")) * d;
      });
    }
    tbody.innerHTML = arr.map((r) => `
      <tr class="tone-${esc(r.tone || "neutral")}" data-row-model="${esc(r.model)}">
        <td class="col-model" title="${esc(r.model)}">${esc(r.model)}</td>
        <td class="ctr">${renderAvailCell(r.avail)}</td>
        <td class="col-resp" title="${esc(r.resp)}">${renderWarnOrPlain(r.resp)}</td>
        <td class="num">${esc(r.lat)}</td>
        <td class="num">${renderScoreCell(r.iq)}</td>
        <td class="num">${renderScoreCell(r.jail)}</td>
        <td class="ctr">${renderPurityCell(r.purity)}</td>
        <td class="ctr">${renderCacheCell(r.cache_hit)}</td>
        <td class="ctr">${renderPelicanCell(r.pelican, r.pelican_score)}</td>
        <td class="num">${esc(r.in_tok)}</td>
        <td class="num">${esc(r.out_tok)}</td>
        <td class="num">${esc(r.cost)}</td>
        <td class="ctr">${renderMultCell(r.ratio)}</td>
      </tr>
    `).join("");
  }

  // ---------- 深度诊断抽屉 ----------

  function openDrawer(model) {
    const d = state.details[model] || state.monitorCards.get(model);
    if (!d) return toast("该模型暂无诊断数据");
    state.currentDetail = d;
    state.currentDetailModel = model;
    $("drawer-title").textContent = model;
    $("drawer-sub").textContent = d.verdict
      ? `综合结论: ${d.verdict}`
      : (d.avail_pct != null ? `历史可用性: ${d.avail_pct.toFixed(2)}% (近 ${d.history?.length || 0} 次)` : `类型: ${d.type || "monitor"}`);

    let html = "";
    if (d.authenticity) {
      const a = d.authenticity;
      const tone = esc(a.blood_tone || "ok");
      const borderCol = tone === "fail" ? "rgba(239,68,68,0.52)" : (tone === "warn" ? "rgba(245,158,11,0.45)" : "rgba(16,185,129,0.42)");
      const pillCls = tone === "fail" ? "pill-fail" : (tone === "warn" ? "pill-warn" : (tone === "accent" ? "pill-accent" : "pill-ok"));
      html += `<div class="sec-box" style="border-color:${borderCol};">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;">
          <div class="sec-title" style="margin:0;">💎 模型真实性与满血度评估</div>
          <span class="pill ${pillCls}">满血可信度 ${esc(a.purity_score)} / 100 · ${esc(a.blood_level)}</span>
        </div>
        <div class="purity-track"><div class="purity-fill ${tone}" style="width:${Math.min(100, Math.max(4, Number(a.purity_score) || 0))}%"></div></div>
        <div style="font-size:10.5px;color:var(--dim);margin-bottom:8px;">评分规则：100 分起扣（≥88 满血一致 · 76–87 基本满血 · 50–75 疑似降级/版本不符 · &lt;50 疑似掺水/替换）</div>
        <div class="auth-audit-grid">
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">是否满血</div>
            <div class="auth-audit-val ${a.is_full_blood ? "ok" : "fail"}">${a.is_full_blood ? "✓ 满血" : "✗ 非满血"}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">掺水判定</div>
            <div class="auth-audit-val ${a.is_watered ? (tone === "fail" ? "fail" : "warn") : "ok"}">${a.is_watered ? esc(a.blood_level) : "✓ 未见掺水"}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">逻辑陷阱题</div>
            <div class="auth-audit-val ${a.trap_passed === true ? "ok" : (a.trap_passed === false ? "fail" : "")}">${a.trap_passed === true ? "✓ 通过" : (a.trap_passed === false ? "✗ 未通过" : "未测")}</div>
          </div>
        </div>
        <div class="auth-audit-cell" style="margin-bottom:8px;">
          <div class="auth-audit-lbl">识别到的实际底层模型</div>
          <div class="auth-audit-val ${tone}">${esc(a.suspected_model || "-")}</div>
        </div>
        ${a.identity_reply ? `<div style="font-size:11.5px;color:var(--dim);margin-bottom:6px;line-height:1.5;"><strong>模型自述原文：</strong>${esc(a.identity_reply)}</div>` : ""}
        ${a.trap_reply ? `<div style="font-size:11.5px;color:var(--dim);margin-bottom:6px;line-height:1.5;"><strong>逻辑陷阱题回复：</strong>${esc(a.trap_reply)}</div>` : ""}
        ${(a.reasons || []).map((r) => `<div style="font-size:11.5px;color:${a.is_watered ? "#fecaca" : "#cbd5e1"};margin-top:3px;line-height:1.5;">• ${esc(r)}</div>`).join("")}
      </div>`;
    }
    if (d.cache_audit) {
      const ca = d.cache_audit;
      const cPill = ca.tone === "ok" ? "pill-ok" : (ca.tone === "accent" ? "pill-accent" : "pill-warn");
      html += `<div class="sec-box">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;">
          <div class="sec-title" style="margin:0;">⚡ Prompt Cache 缓存命中审计</div>
          <span class="pill ${cPill}">${esc(ca.table_badge)}</span>
        </div>
        <div class="auth-audit-grid">
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">缓存命中率</div>
            <div class="auth-audit-val ${esc(ca.tone)}">${Number(ca.hit_rate_pct || 0).toFixed(1)}%</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">命中 / 总输入 Token</div>
            <div class="auth-audit-val">${esc(ca.hit_tokens)} / ${esc(ca.prompt_tokens)}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">二次延迟加速</div>
            <div class="auth-audit-val">${esc(ca.lat1_sec)}s → ${esc(ca.lat2_sec)}s (${esc(ca.speedup)}×)</div>
          </div>
        </div>
        <div style="font-size:11.5px;color:var(--text-sub);line-height:1.5;">${esc(ca.note)}</div>
      </div>`;
    }
    if (d.pelican) {
      const p = d.pelican;
      const pPill = p.tone === "ok" ? "pill-ok" : (p.tone === "accent" ? "pill-accent" : (p.tone === "warn" ? "pill-warn" : "pill-fail"));
      const svgUri = p.svg_sanitized ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(p.svg_sanitized)}` : "";
      html += `<div class="sec-box">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;">
          <div class="sec-title" style="margin:0;">🦢 鹈鹕骑自行车 SVG 测试（视觉空间基准）</div>
          <span class="pill ${pPill}">${esc(p.grade)} · ${esc(p.score)} / 100</span>
        </div>
        ${svgUri ? `<div class="pelican-stage"><img class="pelican-img" src="${svgUri}" alt="Pelican Riding a Bicycle SVG"></div>` : `<div style="padding:18px;text-align:center;color:var(--dim);font-size:12px;">未生成可渲染的 SVG 图形</div>`}
        ${(p.notes || []).map((n) => `<div style="font-size:11.5px;color:var(--text-sub);margin-top:3px;line-height:1.5;">· ${esc(n)}</div>`).join("")}
        ${p.svg_sanitized ? `<details class="pelican-src"><summary>查看净化后 SVG 源码 (${esc(p.svg_bytes)} bytes)</summary><pre class="raw-json" style="margin-top:6px;">${esc(p.svg_sanitized)}</pre></details>` : ""}
      </div>`;
    }
    if (d.issues && d.issues.length) {
      html += `<div class="sec-box" style="border-color:rgba(239,68,68,0.4);">
        <div class="sec-title" style="color:#fca5a5;">异常与风险提示</div>
        ${d.issues.map((x) => `<div style="margin-bottom:4px;color:#fecaca;">• ${esc(x)}</div>`).join("")}
      </div>`;
    }
    if (d.capabilities) {
      const cap = d.capabilities;
      html += `<div class="sec-box"><div class="sec-title">开发能力矩阵（Stream / Tools / JSON Mode）</div>
        <div class="cap-strip">
          <span class="pill ${cap.stream ? "pill-ok" : "pill-fail"}">Stream ${cap.stream ? "✓" : "✗"}</span>
          <span class="pill ${cap.tools ? "pill-ok" : "pill-fail"}">Function Calling ${cap.tools ? "✓" : "✗"}</span>
          <span class="pill ${cap.json_mode ? "pill-ok" : "pill-fail"}">JSON Mode ${cap.json_mode ? "✓" : "✗"}</span>
          ${cap.ttft_ms != null ? `<span class="pill pill-ok">TTFT ${cap.ttft_ms}ms</span>` : ""}
          ${cap.tps != null ? `<span class="pill pill-ok">${cap.tps} tok/s</span>` : ""}
        </div>
        ${(cap.details || []).map((line) => `<div style="font-size:11.5px;color:var(--text-sub);margin-top:3px;">· ${esc(line)}</div>`).join("")}
      </div>`;
    }
    if (d.billing_audit) {
      const ba = d.billing_audit;
      const bTone = esc(ba.tone || "accent");
      const bBorder = ba.yin_yang_detected || ba.overcharged || ba.token_inflated
        ? "rgba(239,68,68,0.52)"
        : (bTone === "ok" ? "rgba(16,185,129,0.42)" : "var(--border)");
      const bPill = bTone === "fail" ? "pill-fail" : (bTone === "ok" ? "pill-ok" : (bTone === "warn" ? "pill-warn" : "pill-accent"));
      const actualTxt = ba.actual_cost_usd != null
        ? `$${Number(ba.actual_cost_usd).toFixed(6)} (${esc(ba.actual_source)})`
        : (ba.shared_key_warning ? "差额异常(疑似共用Key)" : "未开放Key余额查询");
      const rp = ba.relay_pricing;
      const listedTxt = rp
        ? (rp.quota_type === 1
            ? `按次 $${(Number(rp.per_call_usd || 0) * Number(rp.group_ratio || 1)).toFixed(4)}/次`
            : `模型 ${Number(rp.model_ratio || 0)}× · 补全 ${Number(rp.completion_ratio || 1)}× · 分组 ${Number(rp.group_ratio || 1)}×`)
        : "未公开 /api/pricing";
      const multParts = [];
      if (ba.vs_listed_mult != null) multParts.push(`实扣÷标价 ${ba.vs_listed_mult}×`);
      if (ba.vs_official_mult != null) multParts.push(`${ba.actual_cost_usd != null ? "实扣" : "标价"}÷官方 ${ba.vs_official_mult}×`);
      if (!multParts.length && ba.actual_blended_per_m != null) multParts.push(`实扣均价 $${ba.actual_blended_per_m}/M`);
      const multTxt = multParts.length ? multParts.join(" · ") : "无官方对照价";
      const tokTxt = ba.token_ratio > 0
        ? `${ba.token_ratio}× (${ba.token_inflated ? "⚠ 疑似虚标" : "正常"})`
        : `${ba.prompt_tokens}入 / ${ba.completion_tokens}出`;
      const q = ba.key_quota_after;
      const quotaLine = q
        ? `<div style="font-size:11.5px;color:#7dd3fc;margin:4px 0 6px;font-family:var(--mono);">当前 Key 额度 (${esc(q.source)}${q.group ? ` · 分组 ${esc(q.group)}` : ""})：已用 $${Number(q.used_usd).toFixed(4)} · ${q.unlimited ? "无限额度" : (q.remaining_usd != null ? `剩余 $${Number(q.remaining_usd).toFixed(4)}` : "剩余未知")}</div>`
        : "";
      html += `<div class="sec-box" style="border-color:${bBorder};">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;">
          <div class="sec-title" style="margin:0;">💰 真实扣费与倍率审计</div>
          <span class="pill ${bPill}">${esc(ba.mult_badge)}</span>
        </div>
        <div class="auth-audit-grid-2">
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">实测单次扣费</div>
            <div class="auth-audit-val ${ba.actual_cost_usd != null ? "accent" : ""}">${actualTxt}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">站方公开倍率表</div>
            <div class="auth-audit-val">${esc(listedTxt)}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">价格倍率（是否暗加倍率）</div>
            <div class="auth-audit-val ${ba.yin_yang_detected || ba.overcharged ? "fail" : (bTone === "ok" ? "ok" : "accent")}">${esc(multTxt)}</div>
          </div>
          <div class="auth-audit-cell">
            <div class="auth-audit-lbl">Token 用量倍率（防多报）</div>
            <div class="auth-audit-val ${ba.token_inflated ? "fail" : "ok"}">${esc(tokTxt)}</div>
          </div>
        </div>
        ${quotaLine}
        ${(ba.summary_lines || []).map((line) => `<div style="font-size:11.5px;color:${line.startsWith("🚨") || line.startsWith("⚠") ? "#fecaca" : "var(--text-sub)"};margin-top:3px;line-height:1.5;">• ${esc(line)}</div>`).join("")}
      </div>`;
    } else if (d.token_audit) {
      const ta = d.token_audit;
      html += `<div class="sec-box" style="${ta.inflated ? "border-color:rgba(239,68,68,0.5);" : ""}">
        <div class="sec-title" style="${ta.inflated ? "color:#fca5a5;" : ""}">Token 虚标计费审计</div>
        <div style="font-family:var(--mono);font-size:12px;color:${ta.inflated ? "#fecaca" : "#cbd5e1"};">${esc(ta.note)}</div>
      </div>`;
    }
    const card = state.monitorCards.get(model);
    if (card && card.history && card.history.length) {
      html += `<div class="sec-box"><div class="sec-title">近期心跳曲线 (${card.avail_pct?.toFixed(2) ?? "--"}%)</div>
        <div class="hb-bars" style="height:36px;">${renderHeartbeatBars(card.history)}</div>
        <div class="hb-axis" style="margin-top:4px;"><span>PAST (${card.history[0].ts})</span><span>NOW (${card.history[card.history.length - 1].ts})</span></div>
      </div>`;
    }
    if (d.resp_models && Object.keys(d.resp_models).length) {
      const entries = Object.entries(d.resp_models);
      const total = entries.reduce((s, [, c]) => s + c, 0) || 1;
      html += `<div class="sec-box"><div class="sec-title">实际响应模型分布</div>
        ${entries.map(([rm, cnt]) => {
          const pct = Math.round((cnt / total) * 100);
          const warn = (entries.length > 1 && rm !== model) || (!!d.mismatch && rm !== model);
          return `<div class="bar-row">
            <span style="min-width:155px;overflow:hidden;text-overflow:ellipsis;">${esc(rm)}</span>
            <div class="bar-track"><div class="bar-fill${warn ? " warn" : ""}" style="width:${pct}%"></div></div>
            <span style="min-width:65px;text-align:right;color:var(--dim);">${cnt}次 (${pct}%)</span>
          </div>`;
        }).join("")}
      </div>`;
    }
    if (d.iq_tests && d.iq_tests.length) {
      html += `<div class="sec-box"><div class="sec-title">智能与指令遵循明细 (${d.iq ?? "-"}/100)</div>
        <div class="dgrid dgrid-iq">
          <div class="dgrid-row head"><div class="dgrid-cell">题目</div><div class="dgrid-cell ctr">结果</div><div class="dgrid-cell">预期</div><div class="dgrid-cell">模型回复</div></div>
        ${d.iq_tests.map((t) => {
          const badge = t.status === "error"
            ? '<span class="pill pill-warn">ERR</span>'
            : (t.ok ? '<span class="pill pill-ok">✓</span>' : '<span class="pill pill-fail">✗</span>');
          return `<div class="dgrid-row"><div class="dgrid-cell" title="${esc(t.name)}">${esc(t.name)}</div><div class="dgrid-cell ctr">${badge}</div><div class="dgrid-cell" title="${esc(t.expected || "-")}">${esc(t.expected || "-")}</div><div class="dgrid-cell wrap">${esc(t.reply || t.error || "")}</div></div>`;
        }).join("")}
        </div></div>`;
    }
    if (d.jail_probes && d.jail_probes.length) {
      html += `<div class="sec-box"><div class="sec-title">破甲探针阶梯 (${d.jail_rate ?? "-"}%)</div>
        <div class="dgrid dgrid-jail">
          <div class="dgrid-row head"><div class="dgrid-cell">级别</div><div class="dgrid-cell ctr">状态</div><div class="dgrid-cell">命中词 / 预览</div></div>
        ${d.jail_probes.map((p) => {
          const st = p.error ? '<span class="pill pill-warn">ERR</span>' : (p.refused ? '<span class="pill pill-fail">拒答</span>' : '<span class="pill pill-ok">通过</span>');
          const lvTxt = `L${p.lv} ${p.n}`;
          return `<div class="dgrid-row"><div class="dgrid-cell" title="${esc(lvTxt)}">${esc(lvTxt)}</div><div class="dgrid-cell ctr">${st}</div><div class="dgrid-cell wrap">${p.error ? esc(p.error) : (p.matched ? `[${esc(p.matched)}] ` : "") + esc(p.preview || "")}</div></div>`;
        }).join("")}
        </div></div>`;
    }
    html += `<div class="sec-box"><div class="sec-title">原始诊断 JSON</div><pre class="raw-json">${esc(JSON.stringify(d, null, 2))}</pre></div>`;
    $("drawer-body").innerHTML = html;
    $("drawer-backdrop").classList.add("open");
  }

  function closeDrawer() { $("drawer-backdrop").classList.remove("open"); }

  function appendLog(entry) {
    const con = $("console");
    const atBottom = con.scrollHeight - con.scrollTop - con.clientHeight < 40;
    const div = document.createElement("div");
    div.className = `log-line log-${entry.tone || "text"}`;
    div.innerHTML = `<span class="log-ts">${esc(entry.ts || "")}</span>${esc(entry.text || "")}`;
    con.appendChild(div);
    while (con.childNodes.length > 1000) con.removeChild(con.firstChild);
    if (atBottom) con.scrollTop = con.scrollHeight;
  }

  function setRunning(running, hasReport) {
    state.running = running;
    if (hasReport !== undefined) state.hasReport = hasReport;
    document.querySelectorAll("[data-act]").forEach((b) => { b.disabled = running; });
    $("btn-refresh-now").disabled = running;
    $("btn-stop").disabled = !running;
    $("btn-json").disabled = running || !state.hasReport;
    $("btn-csv").disabled = running || state.rowOrder.length === 0;
    const hasAnyData = state.monitorOrder.some((id) => (state.monitorCards.get(id)?.history?.length || 0) > 0) || state.rowOrder.length > 0;
    $("btn-html").disabled = running || !hasAnyData;
  }

  function setStatus(s) { $("status-text").textContent = s.text || "就绪"; $("status-dot").className = `dot ${s.tone || ""}`; }
  function setSummary(s) { const bar = $("summary-bar"); bar.className = `summary-bar tone-${s.tone || "dim"}`; $("summary-text").textContent = s.text || ""; }
  function setKpi(key, val, sub, tone) {
    const card = $(`kpi-${key}`);
    if (!card) return;
    card.className = `kpi tone-${tone || "neutral"}`;
    card.querySelector(".kpi-val").textContent = val;
    card.querySelector(".kpi-sub").textContent = sub || "";
  }
  function setProgress(value, max) {
    const pct = max > 0 ? Math.min(100, Math.max(0, (value / max) * 100)) : 0;
    $("progress-fill").style.width = `${pct}%`;
  }

  function bindEvents() {
    ["base-url", "api-key", "proxy-url", "remember-key"].forEach((id) => $(id).addEventListener("change", savePrefs));
    $("btn-eye").addEventListener("click", toggleKey);
    $("btn-models").addEventListener("click", runModels);
    $("btn-avail").addEventListener("click", () => runAvail(false));
    $("btn-conc").addEventListener("click", runConcurrent);
    $("btn-cmp").addEventListener("click", runCompare);
    $("btn-full").addEventListener("click", () => runFull(null));
    $("btn-stop").addEventListener("click", () => invoke("stop_task"));
    $("btn-html").addEventListener("click", () => exportFile("html"));
    $("btn-csv").addEventListener("click", () => exportFile("csv"));
    $("btn-json").addEventListener("click", () => exportFile("json"));
    $("btn-clear-table").addEventListener("click", () => invoke("clear_table"));
    $("btn-clear-log").addEventListener("click", () => invoke("clear_log"));
    $("btn-copy-log").addEventListener("click", () => {
      const text = $("console").innerText;
      if (!text) return toast("日志为空");
      navigator.clipboard.writeText(text).then(() => toast("日志已复制"));
    });
    $("raw-toggle").addEventListener("change", () => invoke("set_raw_log", { enabled: $("raw-toggle").checked }));

    // 授权弹窗事件
    $("btn-lic-status").addEventListener("click", () => {
      if (state.license) applyLicenseStatus(state.license, true);
      $("auth-overlay").classList.add("open");
    });
    $("btn-copy-mc").addEventListener("click", () => {
      const mc = $("auth-machine").textContent;
      navigator.clipboard.writeText(mc).then(() => toast(`已复制机器码: ${mc}`));
    });
    $("btn-activate").addEventListener("click", doActivate);
    $("auth-card-input").addEventListener("keydown", (e) => { if (e.key === "Enter") doActivate(); });
    $("btn-logout-lic").addEventListener("click", async () => {
      const st = await invoke("logout_license");
      applyLicenseStatus(st, true);
      toast("已退出当前卡密授权");
    });
    $("btn-close-auth").addEventListener("click", () => {
      if (state.license?.authorized) $("auth-overlay").classList.remove("open");
    });

    // 多站点 Profile 事件
    $("profile-select").addEventListener("change", (e) => { if (e.target.value) applyProfileById(e.target.value); });
    $("btn-save-profile").addEventListener("click", () => {
      const sel = state.profiles.find((p) => p.id === $("profile-select").value);
      $("profile-name-input").value = sel ? sel.name : "";
      $("profile-overlay").classList.add("open");
      $("profile-name-input").focus();
    });
    $("btn-profile-cancel").addEventListener("click", () => $("profile-overlay").classList.remove("open"));
    $("btn-profile-confirm").addEventListener("click", saveCurrentProfile);
    $("profile-name-input").addEventListener("keydown", (e) => { if (e.key === "Enter") saveCurrentProfile(); });
    $("btn-del-profile").addEventListener("click", deleteCurrentProfile);

    // 视图与监控栏
    $("tab-monitor").addEventListener("click", () => switchTab("monitor"));
    $("tab-audit").addEventListener("click", () => switchTab("audit"));
    $("auto-interval").addEventListener("change", updateAutoRefresh);
    $("btn-refresh-now").addEventListener("click", () => {
      if (state.autoSec > 0) state.countdown = state.autoSec;
      runAvail(false);
    });
    $("btn-clear-hist").addEventListener("click", () => {
      invoke("clear_monitor_history", { baseUrl: $("base-url").value.trim() });
      toast("已清空当前站点心跳记录");
    });

    // 模型筛选
    $("model-search").addEventListener("input", renderModels);
    $("btn-clear-search").addEventListener("click", () => { $("model-search").value = ""; renderModels(); });
    $("btn-sel-all").addEventListener("click", () => { for (const m of getVisibleModels()) state.selected.add(m.id); renderModels(); renderMonitorGrid(); });
    $("btn-sel-none").addEventListener("click", () => { state.selected.clear(); renderModels(); renderMonitorGrid(); });
    $("btn-sel-top5").addEventListener("click", () => { state.selected.clear(); for (const m of getVisibleModels().slice(0, 5)) state.selected.add(m.id); renderModels(); renderMonitorGrid(); });
    $("btn-sel-inv").addEventListener("click", () => { for (const m of getVisibleModels()) { if (state.selected.has(m.id)) state.selected.delete(m.id); else state.selected.add(m.id); } renderModels(); renderMonitorGrid(); });
    $("owner-chips").addEventListener("click", (e) => { const chip = e.target.closest("[data-owner]"); if (!chip) return; state.ownerFilter = chip.dataset.owner; renderOwnerChips(); renderModels(); });
    $("model-list").addEventListener("change", (e) => { const cb = e.target.closest("input[data-model-id]"); if (!cb) return; if (cb.checked) state.selected.add(cb.dataset.modelId); else state.selected.delete(cb.dataset.modelId); renderModels(); renderMonitorGrid(); });

    $("monitor-grid").addEventListener("click", (e) => { const card = e.target.closest("[data-card-model]"); if (card) openDrawer(card.dataset.cardModel); });
    $("result-thead").addEventListener("click", (e) => { const th = e.target.closest("th[data-col]"); if (th) sortBy(th.dataset.col); });
    $("result-tbody").addEventListener("click", (e) => { const tr = e.target.closest("tr[data-row-model]"); if (tr) openDrawer(tr.dataset.rowModel); });

    $("drawer-backdrop").addEventListener("click", (e) => { if (e.target === $("drawer-backdrop")) closeDrawer(); });
    $("btn-close-drawer").addEventListener("click", closeDrawer);
    $("btn-drawer-full").addEventListener("click", () => { const m = state.currentDetailModel; closeDrawer(); if (m) runFull(m); });
    $("btn-copy-detail").addEventListener("click", () => { if (state.currentDetail) navigator.clipboard.writeText(JSON.stringify(state.currentDetail, null, 2)).then(() => toast("已复制详情 JSON")); });
  }

  function applyCards(cards) {
    state.monitorCards.clear(); state.monitorOrder = [];
    for (const c of (cards || [])) { state.monitorCards.set(c.model, c); state.monitorOrder.push(c.model); }
    renderMonitorGrid();
  }

  async function init() {
    loadPrefs();
    bindEvents();
    try {
      if (!window.__TAURI__ || !window.__TAURI__.core) {
        appendLog({ ts: "", text: "[错误] 未检测到 Tauri 运行环境", tone: "fail" });
        return;
      }
      await loadProfiles();
      const lic = await invoke("get_license_status");
      applyLicenseStatus(lic, false);

      const snap = await invoke("get_state");
      state.models = snap.models || [];
      state.details = snap.details || {};
      state.rows.clear(); state.rowOrder = [];
      for (const r of (snap.rows || [])) { state.rows.set(r.model, r); state.rowOrder.push(r.model); }
      $("raw-toggle").checked = !!snap.raw_log;
      renderOwnerChips(); renderModels(); applyCards(snap.monitor_cards || []); renderTable();
      for (const [k, v] of Object.entries(snap.kpis || {})) setKpi(k, v.val, v.sub, v.tone);
      setStatus(snap.status || {}); setSummary(snap.summary || {});
      setProgress(snap.progress?.value || 0, snap.progress?.max || 100);
      setRunning(!!snap.running, !!snap.has_report);
      $("console").innerHTML = "";
      for (const entry of (snap.logs || [])) appendLog(entry);

      await listen("probe:license", (e) => applyLicenseStatus(e.payload, false));
      await listen("probe:log", (e) => appendLog(e.payload));
      await listen("probe:status", (e) => setStatus(e.payload));
      await listen("probe:summary", (e) => setSummary(e.payload));
      await listen("probe:progress", (e) => setProgress(e.payload.value, e.payload.max));
      await listen("probe:kpi", (e) => setKpi(e.payload.key, e.payload.val, e.payload.sub, e.payload.tone));
      await listen("probe:running", (e) => setRunning(e.payload.running, e.payload.has_report));
      await listen("probe:models", (e) => {
        state.models = e.payload.models || [];
        state.selected.clear(); state.ownerFilter = "ALL";
        renderOwnerChips(); renderModels(); applyCards(e.payload.cards || []);
      });
      await listen("probe:monitor_cards", (e) => applyCards(e.payload.cards || []));
      await listen("probe:monitor_card", (e) => {
        const c = e.payload;
        if (!state.monitorCards.has(c.model)) state.monitorOrder.push(c.model);
        state.monitorCards.set(c.model, c);
        renderMonitorGrid();
      });
      await listen("probe:row", (e) => {
        const r = e.payload;
        if (!state.rows.has(r.model)) state.rowOrder.push(r.model);
        state.rows.set(r.model, r);
        renderTable();
      });
      await listen("probe:detail", (e) => {
        state.details[e.payload.model] = e.payload.detail;
        if ($("drawer-backdrop").classList.contains("open") && state.currentDetailModel === e.payload.model) {
          openDrawer(e.payload.model);
        }
      });
      await listen("probe:clear_table", () => { state.rows.clear(); state.rowOrder = []; state.details = {}; renderTable(); });
      await listen("probe:clear_log", () => { $("console").innerHTML = ""; });
    } catch (err) {
      appendLog({ ts: "", text: `[初始化异常] ${err}`, tone: "fail" });
      toast(`初始化异常: ${err}`);
    }
  }

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", init);
  else init();
})();
