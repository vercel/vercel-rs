(function () {
	"use strict";
	const root = new URL(".", document.currentScript.src).href;
	const data = window.RDD || { pages: [], index: "rdd-index.html" };
	const strip = (u) => u.split(/[?#]/)[0];
	// Pages are keyed by file path, but a server also serves index.html at the bare directory URL.
	const rel = (u) => {
		if (!u.startsWith(root)) return null;
		const p = decodeURIComponent(strip(u).slice(root.length));
		return p === "" || p.endsWith("/") ? p + "index.html" : p;
	};
	const here = rel(location.href);
	const pages = data.pages;
	const pageIdx = pages.findIndex((p) => p.path === here);

	// A module's entry counts every change beneath it, not just those on its own page.
	const status = new Map();
	for (const p of pages) {
		const parts = p.path.split("/");
		for (let i = 1; i < parts.length; i++) {
			const idx = parts.slice(0, i).join("/") + "/index.html";
			if (idx === p.path) continue;
			const e = status.get(idx) || { status: "modified", n: 0 };
			e.n += p.n;
			status.set(idx, e);
		}
	}
	for (const p of pages) {
		const e = status.get(p.path);
		status.set(p.path, { status: p.status, n: p.n + (e ? e.n : 0) });
	}

	function badge(e, compact) {
		if (e.status === "added") return "new";
		if (e.status === "removed") return "removed";
		return compact ? String(e.n) : `${e.n} change${e.n === 1 ? "" : "s"}`;
	}

	function decorate() {
		const sel = ".sidebar a[href], dl.item-table dt a[href], ul.all-items a[href]";
		for (const a of document.querySelectorAll(sel)) {
			if (a.dataset.rddSeen || a.getAttribute("href").includes("#")) continue;
			a.dataset.rddSeen = "1";
			const r = rel(a.href);
			const e = r !== null && r !== here && status.get(r);
			if (!e) continue;
			a.classList.add("rdd-link", "rdd-link-" + e.status);
			a.dataset.rddBadge = badge(e, a.closest(".sidebar") !== null);
			a.title = `${a.title ? a.title + " — " : ""}${badge(e, false)} (${data.old} → ${data.new})`;
		}
	}

	const stops = Array.from(document.querySelectorAll("[data-rdd]"));
	let cur = -1;
	let counter;
	let hidden = false;
	const stepButtons = [];
	let toggle;

	function label() {
		if (hidden) return "changes hidden";
		if (cur >= 0) return `${cur + 1} / ${stops.length}`;
		return stops.length ? `${stops.length} change${stops.length > 1 ? "s" : ""}` : "no changes here";
	}

	function show(i) {
		if (cur >= 0) stops[cur].classList.remove("rdd-current");
		cur = i;
		const el = stops[i];
		for (let p = el; p; p = p.parentElement) if (p.tagName === "DETAILS") p.open = true;
		el.classList.add("rdd-current");
		el.scrollIntoView({ block: "start" });
		counter.textContent = label();
	}

	function setHidden(on) {
		hidden = on;
		document.documentElement.classList.toggle("rdd-off", on);
		for (const b of stepButtons) b.disabled = on;
		toggle.textContent = on ? "show changes" : "hide changes";
		counter.textContent = label();
		try {
			localStorage.setItem("rdd-off", on ? "1" : "");
		} catch (e) {
			// storage can be unavailable (private windows, some file:// setups); the toggle still works per page
		}
	}

	function go(path, hash) {
		location.href = root + path.split("/").map(encodeURIComponent).join("/") + hash;
	}

	function otherPage(dir) {
		let i;
		if (pageIdx >= 0) {
			i = pageIdx + dir;
		} else {
			i = pages.findIndex((p) => p.path > here);
			if (i < 0) i = pages.length;
			if (dir < 0) i -= 1;
		}
		if (i < 0 || i >= pages.length) go(data.index, "");
		else go(pages[i].path, dir > 0 ? "#rdd-first" : "#rdd-last");
	}

	function step(dir) {
		if (hidden) return;
		const i = cur + dir;
		if (cur < 0 && dir < 0) otherPage(-1);
		else if (i >= 0 && i < stops.length) show(i);
		else otherPage(dir);
	}

	function button(label, title, fn) {
		const b = document.createElement("button");
		b.textContent = label;
		b.title = title;
		b.addEventListener("click", fn);
		return b;
	}

	function init() {
		const nav = document.createElement("div");
		nav.id = "rdd-nav";
		counter = document.createElement("span");
		counter.textContent = label();
		stepButtons.push(button("▲", "Previous change (p)", () => step(-1)), button("▼", "Next change (n)", () => step(1)));
		toggle = button("hide changes", "Show the page without diff markup (d)", () => setHidden(!hidden));
		const range = document.createElement("span");
		range.className = "rdd-range";
		range.textContent = `${data.old} → ${data.new}`;
		const all = document.createElement("a");
		all.href = root + data.index;
		all.textContent = "all changes";
		nav.append(range, stepButtons[0], counter, stepButtons[1], toggle, all);
		document.body.append(nav);
		let saved = false;
		try {
			saved = localStorage.getItem("rdd-off") === "1";
		} catch (e) {
			saved = false;
		}
		if (saved) setHidden(true);

		document.addEventListener("keydown", (e) => {
			if (e.ctrlKey || e.altKey || e.metaKey) return;
			const t = e.target;
			if (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName)) return;
			if (e.key === "n") step(1);
			else if (e.key === "p") step(-1);
			else if (e.key === "d") setHidden(!hidden);
		});

		decorate();
		const sidebar = document.querySelector(".sidebar");
		if (sidebar) new MutationObserver(decorate).observe(sidebar, { childList: true, subtree: true });

		if (!stops.length || hidden) return;
		if (location.hash === "#rdd-first") show(0);
		else if (location.hash === "#rdd-last") show(stops.length - 1);
		else if (location.hash.length > 1) {
			const target = document.getElementById(decodeURIComponent(location.hash.slice(1)));
			const i = target ? stops.findIndex((s) => s === target || s.contains(target) || target.contains(s)) : -1;
			if (i >= 0) show(i);
		}
	}

	init();
})();
