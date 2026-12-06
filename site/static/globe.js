// Phase — Interactive liquid-glass orthographic globe (zero deps, zero network fetches).
(() => {
  const cv = document.getElementById("phase-globe");
  if (!cv || !cv.getContext) return;
  const c = cv.getContext("2d"), stEl = document.getElementById("phase-globe-status");
  const { sin: S, cos: C, min: MN, max: MX, abs: AB, hypot: HY, round: RD, asin: AS, sqrt: SQ, PI } = Math;
  const DEG = PI / 180, TAU = PI * 2, F = "-apple-system,BlinkMacSystemFont,system-ui,sans-serif";
  const rgba = (a, o) => `rgba(${a[0]},${a[1]},${a[2]},${o})`, wht = (o) => `rgba(255,255,255,${o})`, now = () => performance.now() * 0.001;

  // Compact [lon,lat,...] landmass polygons for stippled continents.
  const LAND = [
    [-168,66,-156,71,-132,69,-94,68,-78,62,-62,59,-54,48,-66,44,-75,36,-81,25,-83,30,-97,26,-97,18,-87,21,-83,10,-78,8,-84,11,-93,15,-106,20,-112,28,-117,32,-124,41,-125,49,-138,59,-154,58,-165,60],
    [-52,60,-42,60,-20,70,-18,81,-46,83,-68,77,-58,68],
    [-79,9,-72,12,-60,8,-50,1,-35,-6,-38,-14,-42,-23,-53,-34,-65,-42,-68,-55,-74,-52,-73,-38,-71,-18,-81,-5],
    [-9,37,-9,43,-2,44,-4,48,2,51,8,54,10,58,5,61,15,69,29,71,42,66,52,60,50,48,40,47,32,46,28,41,23,37,19,40,16,38,12,42,13,45,8,44,4,43,0,39,-5,36],
    [-10,52,-6,58,0,58,2,52,-5,50],
    [-17,15,-13,28,-6,36,10,37,12,33,24,32,33,31,43,12,51,12,41,-2,40,-15,33,-26,20,-35,15,-28,12,-16,9,-1,4,5,-8,5],
    [44,-25,47,-25,50,-15,49,-12,45,-16,43,-21],
    [35,32,42,37,48,30,56,26,60,22,52,16,44,13,39,21],
    [48,59,68,72,104,77,140,73,172,66,162,56,142,54,136,44,129,35,126,38,121,39,122,31,114,22,108,16,109,11,103,1,99,8,96,17,89,22,80,8,72,21,66,25,56,27,48,30,45,42,50,52],
    [130,31,135,34,141,36,145,44,140,42,136,37,131,34],
    [96,5,105,-6,115,-8,118,4,110,2,104,-2],
    [114,-22,122,-17,131,-12,136,-12,143,-11,149,-21,153,-28,150,-37,140,-38,132,-32,122,-34,114,-34,113,-26],
    [167,-46,172,-44,178,-37,174,-35,172,-41]
  ];

  // [lat, lon, country, device, app, kind, featured]
  const NODES = [
    [44.5,-76.5,"Canada","MacBook Pro","LUCID","Inference",1],
    [30.3,-97.7,"United States","Desktop GPU","LUCID","Inference",0],
    [47.6,-122.3,"United States","Workstation","PLASM","Compute",0],
    [19.4,-99.1,"Mexico","Laptop","LUCID","Inference",0],
    [-23.5,-46.6,"Brazil","Laptop","PLASM","Compute",1],
    [51.5,-0.1,"United Kingdom","Mac Studio","LUCID","Inference",0],
    [52.5,13.4,"Germany","Linux Box","PLASM","Compute",0],
    [45.5,9.2,"Italy","Workstation","LUCID","Inference",1],
    [50.4,30.5,"Ukraine","PC","LUMEN","Images",1],
    [25.2,55.3,"Dubai","Mac","LUCID","Inference",1],
    [-1.3,36.8,"Kenya","Laptop","LUCID","Inference",0],
    [-18.9,47.5,"Madagascar","Laptop","PLASM","Compute",1],
    [13.0,77.6,"India","Desktop PC","PLASM","Compute",0],
    [1.3,103.8,"Singapore","Mini PC","LUMEN","Images",0],
    [37.6,127.0,"South Korea","Workstation","LUMEN","Images",0],
    [35.7,139.7,"Japan","Desktop PC","LUMEN","Images",1],
    [-33.9,151.2,"Australia","Mac Mini","LUCID","Inference",0]
  ].map((r, i) => ({ la:r[0], lo:r[1], ct:r[2], dv:r[3], ap:r[4], kd:r[5], ft:r[6], ph:i*1.17, h:0.135+(i%3)*0.026, ls:-999 }));

  const vec = (la, lo) => { const p = la*DEG, l = lo*DEG; return [C(p)*S(l), S(p), C(p)*C(l)]; };
  const inP = (x, y, p) => {
    let k = false;
    for (let i = 0, j = p.length - 2; i < p.length; j = i, i += 2)
      if (((p[i+1] > y) !== (p[j+1] > y)) && (x < ((p[j]-p[i])*(y-p[i+1]))/(p[j+1]-p[i+1]+1e-9) + p[i])) k = !k;
    return k;
  };
  const disc = (x, y, r, f, s, w) => {
    c.beginPath(); c.arc(x, y, r, 0, TAU);
    if (f) { c.fillStyle = f; c.fill(); }
    if (s) { c.strokeStyle = s; if (w) c.lineWidth = w; c.stroke(); }
  };
  const grad = (x0, y0, r0, x1, y1, r1, st) => {
    const g = c.createRadialGradient(x0, y0, r0, x1, y1, r1);
    for (let i = 0; i < st.length; i += 2) g.addColorStop(st[i], st[i+1]);
    return g;
  };

  // Pre-compute stippled land dots via Fibonacci sphere.
  const DOTS = [], G = PI * (3 - SQ(5));
  for (let i = 0; i < 2200; i++) {
    const la = AS(1 - (i / 2199) * 2) / DEG;
    if (la < -58 || la > 83) continue;
    const lo = ((((i * G) % TAU) + TAU) % TAU) / DEG - 180;
    for (let p = 0; p < LAND.length; p++) if (inP(lo, la, LAND[p])) { DOTS.push(vec(la, lo)); break; }
  }
  NODES.forEach((n) => { n.v = vec(n.la, n.lo); });

  const mqL = matchMedia("(prefers-color-scheme: light)"), mqR = matchMedia("(prefers-reduced-motion: reduce)");
  const isLight = () => { const d = document.documentElement.dataset.theme; return d === "light" || (d !== "dark" && mqL.matches); };
  let red = mqR.matches;

  const LIGHT = {
    h:["rgba(224,0,0,.09)","rgba(130,142,162,.14)"], s:["#fcfdff","#e5e9ef","#c7cdd8"],
    rim:"rgba(25,30,40,.22)", rHi:wht(.88), gr:"rgba(35,42,54,.075)", dt:[64,72,86],
    t:["rgba(42,48,60,.34)","rgba(224,0,0,.85)"], co:[224,24,18], si:[78,92,114],
    gf:wht(.72), gs:"rgba(28,34,44,.28)", tb:wht(.95),
    td:"rgba(20,24,32,.16)", tt:"#141518", sh:wht(.48), gl:wht(.95),
    kc:{ Inference:"#d9160d", Images:"#c2590a", Compute:"#1d5fd1" }
  };
  const DARK = {
    h:["rgba(255,42,30,.16)","rgba(185,198,222,.08)"], s:["#292d36","#17191f","#0d0e12"],
    rim:"rgba(220,228,242,.22)", rHi:"rgba(255,108,94,.25)", gr:"rgba(206,214,228,.06)", dt:[198,206,222],
    t:["rgba(216,224,238,.34)","rgba(255,96,84,.92)"], co:[255,88,74], si:[204,216,236],
    gf:"rgba(240,244,252,.15)", gs:"rgba(235,241,252,.42)", tb:"rgba(20,22,27,.93)",
    td:"rgba(225,232,245,.22)", tt:"#f2f4f8", sh:wht(.09), gl:wht(.42),
    kc:{ Inference:"#ff5b4f", Images:"#fbbf24", Compute:"#7dd3fc" }
  };

  let rL = -0.35, rP = 0.27, vL = 0, vP = 0, drag = false, x0 = 0, y0 = 0, hov = null;
  let scr = [], act = 0, p0 = 0, arcs = [], W = 440, H = 440;

  const rot = (v) => {
    const cL = C(-rL), sL = S(-rL), x1 = v[0]*cL + v[2]*sL, z1 = -v[0]*sL + v[2]*cL;
    const cP = C(rP), sP = S(rP);
    return [x1, v[1]*cP - z1*sP, v[1]*sP + z1*cP];
  };

  const setSt = (n) => {
    if (!stEl || !n) return;
    const cl = n.kd === "Inference" ? "is-lucid" : n.kd === "Images" ? "is-lumen" : "is-plasm";
    stEl.innerHTML = `<span class="globe-dot ${cl}" aria-hidden="true"></span><span class="globe-story">${n.dv} · ${n.ct} · <strong>${n.ap}</strong></span><span class="globe-kind ${cl}">${n.kd}</span>`;
  };

  const pick = (t) => {
    let best = -1, bs = -1e9;
    for (let i = 0; i < NODES.length; i++) {
      const p = rot(NODES[i].v);
      if (p[2] < 0.22) continue;
      const sc = MN(40, t - NODES[i].ls) + (NODES[i].ft ? 14 : 0) + p[2] * 6;
      if (sc > bs) { bs = sc; best = i; }
    }
    act = best < 0 ? (act + 1) % NODES.length : best;
    NODES[act].ls = t; p0 = t;
    const src = NODES[act].v;
    arcs = NODES.map((n, i) => {
      if (i === act) return null;
      const dot = src[0]*n.v[0] + src[1]*n.v[1] + src[2]*n.v[2], z = rot(n.v)[2];
      return dot < 0.85 && dot > -0.65 && z > -0.15 ? { i, dot, z } : null;
    }).filter(Boolean).sort((a, b) => (b.z - a.z) + (AB(a.dot - 0.15) - AB(b.dot - 0.15)))
      .slice(0, 3).map((x, k) => ({ a: act, b: x.i, co: k !== 1, d: 0.34 + k * 0.08 }));
    if (hov === null) setSt(NODES[act]);
  };

  const resize = () => {
    const r = cv.getBoundingClientRect();
    if (!r.width) return;
    const dpr = MN(devicePixelRatio || 1, 2);
    W = RD(r.width); H = RD(r.height || r.width);
    cv.width = RD(W * dpr); cv.height = RD(H * dpr);
    c.setTransform(dpr, 0, 0, dpr, 0, 0);
  };
  resize();
  const redraw = () => { if (red) draw(now()); };
  typeof ResizeObserver !== "undefined" ? new ResizeObserver(() => { resize(); redraw(); }).observe(cv) : addEventListener("resize", resize);

  const draw = (t) => {
    const P = isLight() ? LIGHT : DARK, cx = W * 0.5, cy = H * 0.52, R = MN(W, H) * 0.36;
    c.clearRect(0, 0, W, H);

    disc(cx, cy, R*1.42, grad(cx, cy, R*0.82, cx, cy, R*1.42, [0, P.h[0], 0.58, P.h[1], 1, "rgba(0,0,0,0)"]));
    disc(cx, cy, R, grad(cx - R*0.32, cy - R*0.34, R*0.08, cx, cy, R, [0, P.s[0], 0.62, P.s[1], 1, P.s[2]]));

    c.save(); c.beginPath(); c.arc(cx, cy, R, 0, TAU); c.clip();
    c.strokeStyle = P.gr; c.lineWidth = 0.8;
    const line = (fn, a, b, step) => {
      c.beginPath(); let on = false;
      for (let v = a; v <= b; v += step) {
        const p = rot(fn(v));
        if (p[2] > 0) { on ? c.lineTo(cx + p[0]*R, cy - p[1]*R) : (c.moveTo(cx + p[0]*R, cy - p[1]*R), on = true); } else on = false;
      }
      c.stroke();
    };
    for (let la = -60; la <= 60; la += 30) line((lo) => vec(la, lo), -180, 180, 10);
    for (let lo = -180; lo < 180; lo += 30) line((la) => vec(la, lo), -84, 84, 8);

    for (let i = 0; i < DOTS.length; i++) {
      const p = rot(DOTS[i]);
      if (p[2] > 0.02) disc(cx + p[0]*R, cy - p[1]*R, 0.85 + p[2]*0.72, rgba(P.dt, MN(0.85, 0.14 + p[2]*0.64).toFixed(3)));
    }
    c.fillStyle = grad(cx - R*0.38, cy - R*0.42, R*0.02, cx - R*0.25, cy - R*0.25, R*0.78, [0, P.sh, 1, wht(0)]);
    c.fillRect(cx - R, cy - R, R*2, R*2);
    c.restore();

    disc(cx, cy, R, null, P.rim, 1.15);
    c.strokeStyle = P.rHi; c.lineWidth = 2.2;
    c.beginPath(); c.arc(cx, cy, R - 1.2, -PI*0.85, -PI*0.15); c.stroke();

    const age = red ? 0.62 : MX(0, (t - p0) / 4);
    for (const a of arcs) {
      const uM = (age - a.d) / 0.56;
      if (uM <= 0 || uM >= 1.15) continue;
      const va = NODES[a.a].v, vb = NODES[a.b].v, col = a.co ? P.co : P.si;
      const fd = uM < 0.18 ? uM / 0.18 : uM > 0.85 ? MX(0, (1.15 - uM) / 0.3) : 1;
      c.beginPath(); let on = false, hd = null;
      for (let s = 0; s <= 28; s++) {
        const u = (s / 28) * MN(1, uM);
        const vx = va[0]*(1-u)+vb[0]*u, vy = va[1]*(1-u)+vb[1]*u, vz = va[2]*(1-u)+vb[2]*u;
        const iv = (1 + S(u * PI) * 0.24) / (HY(vx, vy, vz) || 1), p = rot([vx*iv, vy*iv, vz*iv]);
        if (!(p[2] < 0 && HY(p[0], p[1]) < 0.98)) {
          const sx = cx + p[0]*R, sy = cy - p[1]*R;
          on ? c.lineTo(sx, sy) : (c.moveTo(sx, sy), on = true);
          if (s === 28) hd = [sx, sy];
        } else on = false;
      }
      c.strokeStyle = rgba(col, (fd * 0.72).toFixed(3)); c.lineWidth = a.co ? 1.7 : 1.35; c.stroke();
      if (hd && uM < 1) disc(hd[0], hd[1], 2.8, rgba(col, (fd * 0.95).toFixed(3)));
    }

    scr = [];
    for (let i = 0; i < NODES.length; i++) {
      const n = NODES[i], p = rot(n.v);
      if (p[2] < -0.06) continue;
      const isA = i === act, isH = hov === i, bob = red ? 0 : S(t*1.45 + n.ph)*0.016;
      const lf = 1 + n.h + bob + (isA ? 0.03 : 0) + (isH ? 0.025 : 0);
      scr.push({ i, n, z: p[2], vis: MN(1, (p[2] + 0.06) / 0.3), sx: cx + p[0]*R, sy: cy - p[1]*R, bx: cx + p[0]*R*lf, by: cy - p[1]*R*lf, rad: (5.4 + p[2]*2.4)*(isA ? 1.24 : isH ? 1.2 : 1), isA, isH });
    }
    scr.sort((a, b) => a.z - b.z);

    for (const s of scr) {
      const ac = P.kc[s.n.kd], hi = s.isA || s.isH;
      c.save(); c.globalAlpha = s.vis;
      c.strokeStyle = hi ? P.t[1] : P.t[0]; c.lineWidth = hi ? 1.35 : 0.9;
      c.beginPath(); c.moveTo(s.sx, s.sy); c.lineTo(s.bx, s.by); c.stroke();
      disc(s.sx, s.sy, s.isA ? 2.6 : 1.8, hi ? ac : P.t[0]);

      if (s.isA && !red) {
        if (age < 0.36) {
          const d = age / 0.36, e = d*d*(3 - 2*d), drd = 3.9*(1 - e*0.34);
          const dx = s.bx + (s.sx - s.bx)*e, dy = s.by + (s.sy - s.by)*e;
          disc(dx, dy, drd, ac); disc(dx - drd*0.3, dy - drd*0.3, drd*0.32, wht(.8));
        }
        if (age >= 0.32 && age < 0.78) {
          const rT = (age - 0.32) / 0.46;
          c.globalAlpha = s.vis * (1 - rT) * 0.75; disc(s.sx, s.sy, 3 + rT*20, null, ac, 1.4); c.globalAlpha = s.vis;
        }
      }
      if (hi) {
        c.globalAlpha = s.vis * 0.38;
        disc(s.bx, s.by, s.rad*2.4, grad(s.bx, s.by, s.rad*0.4, s.bx, s.by, s.rad*2.4, [0, ac, 1, "rgba(0,0,0,0)"]));
        c.globalAlpha = s.vis;
      }
      disc(s.bx, s.by, s.rad, grad(s.bx - s.rad*0.32, s.by - s.rad*0.35, s.rad*0.1, s.bx, s.by, s.rad, [0, P.gl, 0.55, P.gf, 1, ac]), hi ? ac : P.gs, hi ? 1.4 : 0.95);
      disc(s.bx - s.rad*0.32, s.by - s.rad*0.32, MX(1.2, s.rad*0.22), wht(.86));
      c.restore();
    }

    if (hov !== null) {
      const s = scr.find((x) => x.i === hov);
      if (s) {
        const l1 = `${s.n.ct} · ${s.n.ap}`, l2 = `${s.n.dv} · ${s.n.kd}`;
        c.save(); c.font = `600 12.5px ${F}`; const w1 = c.measureText(l1).width;
        c.font = `500 11px ${F}`; const bw = MX(w1, c.measureText(l2).width) + 22, bh = 40;
        const tx = MX(8, MN(W - bw - 8, s.bx - bw*0.5)), ty = s.by - s.rad - bh - 10 < 8 ? s.by + s.rad + 10 : s.by - s.rad - bh - 10;
        c.fillStyle = P.tb; c.strokeStyle = P.td; c.lineWidth = 1;
        c.beginPath(); c.roundRect ? c.roundRect(tx, ty, bw, bh, 10) : c.rect(tx, ty, bw, bh);
        c.fill(); c.stroke();
        c.fillStyle = P.tt; c.font = `600 12.5px ${F}`; c.fillText(l1, tx + 11, ty + 16);
        c.fillStyle = P.kc[s.n.kd]; c.font = `500 11px ${F}`; c.fillText(l2, tx + 11, ty + 31);
        c.restore();
      }
    }
  };

  const hit = (e) => {
    const r = cv.getBoundingClientRect(), x = e.clientX - r.left, y = e.clientY - r.top;
    for (let i = scr.length - 1; i >= 0; i--) if (HY(x - scr[i].bx, y - scr[i].by) <= scr[i].rad + 9) return scr[i].i;
    return null;
  };
  const on = (e, f) => cv.addEventListener(e, f);
  on("pointerdown", (e) => { drag = true; x0 = e.clientX; y0 = e.clientY; vL = vP = 0; cv.setPointerCapture?.(e.pointerId); cv.style.cursor = "grabbing"; });
  on("pointermove", (e) => {
    if (drag) {
      const sc = 1 / MX(120, MN(W, H) * 0.38);
      vL = -(e.clientX - x0)*sc; vP = (e.clientY - y0)*sc; x0 = e.clientX; y0 = e.clientY;
      rL += vL; rP = MX(-0.68, MN(0.68, rP + vP)); redraw(); return;
    }
    const h = hit(e);
    if (h !== hov) { hov = h; cv.style.cursor = h !== null ? "pointer" : "grab"; setSt(NODES[h !== null ? h : act]); redraw(); }
  });
  const end = () => { if (drag) { drag = false; cv.style.cursor = hov !== null ? "pointer" : "grab"; } };
  on("pointerup", end); on("pointercancel", end);
  on("pointerleave", () => { end(); if (hov !== null) { hov = null; setSt(NODES[act]); redraw(); } });
  cv.style.cursor = "grab";

  new MutationObserver(redraw).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
  mqL.addEventListener?.("change", redraw);
  mqR.addEventListener?.("change", (e) => { red = e.matches; if (!red) { last = performance.now(); requestAnimationFrame(tick); } else redraw(); });

  let last = performance.now();
  pick(last * 0.001);
  const tick = (ms) => {
    const dt = MN(0.05, (ms - last) * 0.001), t = ms * 0.001; last = ms;
    if (!drag) {
      rL += vL - dt * 0.13; rP = MX(-0.68, MN(0.68, rP + vP));
      vL *= 0.92; vP *= 0.92;
      if (AB(vP) < 0.0005) rP += (0.27 - rP) * dt * 0.35;
    }
    if (t - p0 >= 4) pick(t);
    draw(t);
    if (!red) requestAnimationFrame(tick);
  };
  red ? draw(last * 0.001) : requestAnimationFrame(tick);
})();
