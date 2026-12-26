import { api, fmtTok, fmtCny, fmtNum } from './core.js';

let wrappedCache = null;

const FONT_UI = '"Microsoft YaHei UI", "PingFang SC", "Segoe UI", system-ui, sans-serif';
const FONT_NUM = '"Segoe UI Variable Display", "Segoe UI", "SF Pro Display", "Microsoft YaHei UI", sans-serif';
const FONT_MONO = '"Cascadia Mono", "Consolas", "SF Mono", monospace';

const THEMES = {
  midnight: {
    bg1: '#070B17',
    bg2: '#0E162B',
    bg3: '#141B34',
    glow1: 'rgba(10, 132, 255, 0.34)',
    glow2: 'rgba(191, 90, 242, 0.28)',
    glow3: 'rgba(48, 209, 88, 0.14)',
    dot: 'rgba(255, 255, 255, 0.055)',
    card: 'rgba(255, 255, 255, 0.048)',
    cardBorder: 'rgba(255, 255, 255, 0.11)',
    cardShine: 'rgba(255, 255, 255, 0.26)',
    outerBorder: 'rgba(148, 197, 255, 0.22)',
    pillBg: 'rgba(100, 210, 255, 0.12)',
    pillBorder: 'rgba(100, 210, 255, 0.32)',
    fg: '#F5F7FC',
    fgSub: '#9AA8C4',
    fgDim: '#6B7A96',
    accent: '#64D2FF',
    accent2: '#BF5AF2',
    accent3: '#38BDF8',
    green: '#30D158',
    amber: '#FFB340',
    track: 'rgba(255, 255, 255, 0.08)',
    isLight: false,
  },
  appleLight: {
    bg1: '#F7F9FC',
    bg2: '#EEF3FA',
    bg3: '#E4ECF7',
    glow1: 'rgba(10, 132, 255, 0.16)',
    glow2: 'rgba(99, 102, 241, 0.14)',
    glow3: 'rgba(22, 163, 74, 0.09)',
    dot: 'rgba(15, 23, 42, 0.05)',
    card: 'rgba(255, 255, 255, 0.86)',
    cardBorder: 'rgba(15, 23, 42, 0.08)',
    cardShine: 'rgba(255, 255, 255, 0.95)',
    outerBorder: 'rgba(15, 23, 42, 0.10)',
    pillBg: 'rgba(10, 132, 255, 0.10)',
    pillBorder: 'rgba(10, 132, 255, 0.26)',
    fg: '#0F172A',
    fgSub: '#4B5568',
    fgDim: '#7C879C',
    accent: '#0071E3',
    accent2: '#5E5CE6',
    accent3: '#0284C7',
    green: '#16A34A',
    amber: '#D97706',
    track: 'rgba(15, 23, 42, 0.08)',
    isLight: true,
  },
  cyberGold: {
    bg1: '#0D0906',
    bg2: '#17100B',
    bg3: '#21150D',
    glow1: 'rgba(255, 179, 64, 0.28)',
    glow2: 'rgba(255, 105, 97, 0.20)',
    glow3: 'rgba(250, 204, 21, 0.12)',
    dot: 'rgba(255, 214, 153, 0.055)',
    card: 'rgba(255, 242, 224, 0.048)',
    cardBorder: 'rgba(255, 185, 90, 0.17)',
    cardShine: 'rgba(255, 215, 140, 0.34)',
    outerBorder: 'rgba(255, 190, 95, 0.28)',
    pillBg: 'rgba(255, 179, 64, 0.14)',
    pillBorder: 'rgba(255, 179, 64, 0.34)',
    fg: '#FFF7EC',
    fgSub: '#C9B393',
    fgDim: '#8E7A61',
    accent: '#FFB340',
    accent2: '#FF6961',
    accent3: '#FDE047',
    green: '#32D74B',
    amber: '#FFD60A',
    track: 'rgba(255, 225, 180, 0.10)',
    isLight: false,
  },
  emeraldTerm: {
    bg1: '#040F0D',
    bg2: '#071B18',
    bg3: '#0B2421',
    glow1: 'rgba(16, 185, 129, 0.30)',
    glow2: 'rgba(34, 211, 238, 0.22)',
    glow3: 'rgba(52, 211, 153, 0.14)',
    dot: 'rgba(52, 211, 153, 0.065)',
    card: 'rgba(236, 253, 245, 0.042)',
    cardBorder: 'rgba(52, 211, 153, 0.17)',
    cardShine: 'rgba(110, 231, 183, 0.30)',
    outerBorder: 'rgba(52, 211, 153, 0.26)',
    pillBg: 'rgba(16, 185, 129, 0.14)',
    pillBorder: 'rgba(52, 211, 153, 0.36)',
    fg: '#ECFDF5',
    fgSub: '#86BFA9',
    fgDim: '#528A76',
    accent: '#34D399',
    accent2: '#22D3EE',
    accent3: '#6EE7B7',
    green: '#4ADE80',
    amber: '#FBBF24',
    track: 'rgba(167, 243, 208, 0.09)',
    isLight: false,
  },
};

function setActionMsg(msg, isErr = false) {
  const el = document.getElementById('wrappedActionMsg');
  if (!el) return;
  el.textContent = msg;
  el.style.color = isErr ? 'var(--red)' : 'var(--green)';
}

function roundRectPath(ctx, x, y, w, h, r) {
  const rr = Math.min(r, w / 2, h / 2);
  ctx.beginPath();
  ctx.moveTo(x + rr, y);
  ctx.arcTo(x + w, y, x + w, y + h, rr);
  ctx.arcTo(x + w, y + h, x, y + h, rr);
  ctx.arcTo(x, y + h, x, y, rr);
  ctx.arcTo(x, y, x + w, y, rr);
  ctx.closePath();
}

function fitText(ctx, text, maxWidth) {
  const raw = String(text ?? '');
  if (!raw || maxWidth <= 0) return '';
  if (ctx.measureText(raw).width <= maxWidth) return raw;
  let lo = 0;
  let hi = raw.length;
  while (lo < hi) {
    const mid = Math.ceil((lo + hi) / 2);
    if (ctx.measureText(raw.slice(0, mid) + '…').width <= maxWidth) lo = mid;
    else hi = mid - 1;
  }
  return lo > 0 ? raw.slice(0, lo) + '…' : '…';
}

function fillGradientText(ctx, text, x, y, c1, c2, maxWidth) {
  const shown = maxWidth ? fitText(ctx, text, maxWidth) : text;
  const w = Math.max(40, ctx.measureText(shown).width || 120);
  const grad = ctx.createLinearGradient(x, y - 10, x + w, y);
  grad.addColorStop(0, c1);
  grad.addColorStop(1, c2);
  ctx.fillStyle = grad;
  ctx.fillText(shown, x, y);
}

function drawBackdrop(ctx, W, H, T) {
  const bg = ctx.createLinearGradient(0, 0, W, H);
  bg.addColorStop(0, T.bg1);
  bg.addColorStop(0.55, T.bg2);
  bg.addColorStop(1, T.bg3);
  ctx.fillStyle = bg;
  ctx.fillRect(0, 0, W, H);

  // Multi-layer ambient auroras
  const glows = [
    [W * 0.14, H * 0.08, W * 0.56, T.glow1],
    [W * 0.88, H * 0.86, W * 0.54, T.glow2],
    [W * 0.82, H * 0.16, W * 0.36, T.glow3],
  ];
  for (const [gx, gy, gr, gc] of glows) {
    const rad = ctx.createRadialGradient(gx, gy, 10, gx, gy, gr);
    rad.addColorStop(0, gc);
    rad.addColorStop(1, 'transparent');
    ctx.fillStyle = rad;
    ctx.fillRect(0, 0, W, H);
  }

  // Subtle architectural dot matrix for crisp editorial texture
  ctx.fillStyle = T.dot;
  const step = 28;
  for (let y = 20; y < H; y += step) {
    for (let x = 20; x < W; x += step) {
      ctx.beginPath();
      ctx.arc(x, y, 1, 0, Math.PI * 2);
      ctx.fill();
    }
  }

  // Outer fine frame stroke
  roundRectPath(ctx, 1, 1, W - 2, H - 2, 22);
  ctx.strokeStyle = T.outerBorder;
  ctx.lineWidth = 1.5;
  ctx.stroke();
}

function drawGlassCard(ctx, x, y, w, h, r, T, tintColor = null) {
  ctx.save();
  roundRectPath(ctx, x, y, w, h, r);
  ctx.fillStyle = T.card;
  ctx.fill();

  if (tintColor) {
    const tg = ctx.createRadialGradient(x + w * 0.12, y, 4, x + w * 0.12, y, w * 0.72);
    tg.addColorStop(0, tintColor);
    tg.addColorStop(1, 'transparent');
    ctx.fillStyle = tg;
    ctx.fill();
  }

  ctx.strokeStyle = T.cardBorder;
  ctx.lineWidth = 1.25;
  ctx.stroke();

  // Top 1px specular highlight line
  const shine = ctx.createLinearGradient(x + r, y, x + w - r, y);
  shine.addColorStop(0, 'transparent');
  shine.addColorStop(0.5, T.cardShine);
  shine.addColorStop(1, 'transparent');
  ctx.beginPath();
  ctx.moveTo(x + r, y + 0.75);
  ctx.lineTo(x + w - r, y + 0.75);
  ctx.strokeStyle = shine;
  ctx.lineWidth = 1.25;
  ctx.stroke();
  ctx.restore();
}

function drawPill(ctx, x, y, text, T, color = null) {
  ctx.save();
  ctx.font = `600 12px ${FONT_UI}`;
  const tw = ctx.measureText(text).width;
  const pw = tw + 22;
  const ph = 26;
  roundRectPath(ctx, x, y, pw, ph, 13);
  ctx.fillStyle = T.pillBg;
  ctx.fill();
  ctx.strokeStyle = T.pillBorder;
  ctx.lineWidth = 1;
  ctx.stroke();
  ctx.fillStyle = color || T.accent;
  ctx.fillText(text, x + 11, y + 17.5);
  ctx.restore();
  return pw;
}

function drawBrandMark(ctx, x, y, size) {
  const s = size / 24;
  ctx.save();
  ctx.translate(x, y);
  ctx.scale(s, s);
  const drawLayer = (dy, fill, alpha) => {
    ctx.beginPath();
    ctx.moveTo(12, 19.5 - dy);
    ctx.lineTo(4.5, 15.3 - dy);
    ctx.lineTo(12, 11.1 - dy);
    ctx.lineTo(19.5, 15.3 - dy);
    ctx.closePath();
    ctx.globalAlpha = alpha;
    ctx.fillStyle = fill;
    ctx.fill();
  };
  drawLayer(0, '#5856D6', 0.88);
  drawLayer(3.5, '#0A84FF', 0.92);
  drawLayer(7, '#64D2FF', 1);
  ctx.restore();
}

function drawStreakRing(ctx, cx, cy, r, activeDays, streak, T) {
  ctx.save();
  // Ring track
  ctx.beginPath();
  ctx.arc(cx, cy, r, 0, Math.PI * 2);
  ctx.strokeStyle = T.track;
  ctx.lineWidth = 8;
  ctx.stroke();

  // Active arc (cap at 30 days ratio)
  const pct = Math.min(1, Math.max(0.08, (activeDays || 0) / 30));
  const arcGrad = ctx.createLinearGradient(cx - r, cy - r, cx + r, cy + r);
  arcGrad.addColorStop(0, T.accent);
  arcGrad.addColorStop(1, T.accent2);
  ctx.beginPath();
  ctx.arc(cx, cy, r, -Math.PI / 2, -Math.PI / 2 + Math.PI * 2 * pct);
  ctx.strokeStyle = arcGrad;
  ctx.lineWidth = 8;
  ctx.lineCap = 'round';
  ctx.stroke();

  // Center text
  ctx.textAlign = 'center';
  ctx.fillStyle = T.fg;
  ctx.font = `800 30px ${FONT_NUM}`;
  ctx.fillText(String(activeDays || 0), cx, cy + 4);
  ctx.fillStyle = T.fgSub;
  ctx.font = `600 11.5px ${FONT_UI}`;
  ctx.fillText('活跃天数', cx, cy + 22);
  ctx.fillStyle = T.accent;
  ctx.font = `600 11px ${FONT_UI}`;
  ctx.fillText(`连击 ${streak || 0} 天`, cx, cy + r + 20);
  ctx.restore();
}

function splitTokensLabel(n) {
  const v = Number(n) || 0;
  if (v >= 1e9) return { num: (v / 1e9).toFixed(2), unit: 'B' };
  if (v >= 1e6) return { num: (v / 1e6).toFixed(2), unit: 'M' };
  if (v >= 1e3) return { num: (v / 1e3).toFixed(1), unit: 'K' };
  return { num: String(Math.round(v)), unit: '' };
}

function drawBigStat(ctx, num, unit, x, y, numSize, c1, c2, unitColor) {
  ctx.save();
  ctx.font = `800 ${numSize}px ${FONT_NUM}`;
  const nw = ctx.measureText(num).width;
  fillGradientText(ctx, num, x, y, c1, c2);
  if (unit) {
    ctx.font = `700 ${Math.round(numSize * 0.48)}px ${FONT_NUM}`;
    ctx.fillStyle = unitColor;
    ctx.fillText(unit, x + nw + 5, y - 2);
  }
  ctx.restore();
}

function drawTokenMixBar(ctx, x, y, w, h, tot, T) {
  const cr = Math.max(0, Number(tot.cacheRead || 0));
  const inp = Math.max(0, Number(tot.input || 0));
  const outp = Math.max(0, Number(tot.output || 0));
  const sum = Math.max(1, cr + inp + outp);
  const wCr = (cr / sum) * w;
  const wIn = (inp / sum) * w;
  const wOut = Math.max(0, w - wCr - wIn);

  ctx.save();
  roundRectPath(ctx, x, y, w, h, h / 2);
  ctx.clip();
  ctx.fillStyle = T.green;
  ctx.fillRect(x, y, wCr, h);
  ctx.fillStyle = T.accent;
  ctx.fillRect(x + wCr, y, wIn, h);
  ctx.fillStyle = T.accent2;
  ctx.fillRect(x + wCr + wIn, y, wOut, h);
  ctx.restore();
}

function drawModelsBlock(ctx, x, y, w, h, models, maxRows, T) {
  drawGlassCard(ctx, x, y, w, h, 20, T);
  ctx.fillStyle = T.fg;
  ctx.font = `700 17px ${FONT_UI}`;
  ctx.fillText(`主力模型 Top ${Math.min(maxRows, Math.max(1, models.length))}`, x + 22, y + 36);
  ctx.fillStyle = T.fgDim;
  ctx.font = `500 12px ${FONT_UI}`;
  ctx.textAlign = 'right';
  ctx.fillText('按总 Token 占比排序', x + w - 22, y + 36);
  ctx.textAlign = 'left';

  const list = (models || []).slice(0, maxRows);
  if (!list.length) {
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 14px ${FONT_UI}`;
    ctx.fillText('暂无模型数据', x + 22, y + 84);
    return;
  }

  const medals = ['#FFB340', '#CBD5E1', '#CD7F32', T.accent];
  const barW = w - 44;
  const availH = h - 66;
  const rowStep = Math.min(54, availH / list.length);
  const topShare = Math.max(1, ...list.map(m => m.share || 0));

  list.forEach((m, i) => {
    const ry = y + 66 + i * rowStep;
    // Rank medal circle
    ctx.beginPath();
    ctx.arc(x + 31, ry - 4, 9.5, 0, Math.PI * 2);
    ctx.fillStyle = T.isLight ? 'rgba(15,23,42,0.06)' : 'rgba(255,255,255,0.08)';
    ctx.fill();
    ctx.strokeStyle = medals[i] || T.accent;
    ctx.lineWidth = 1.5;
    ctx.stroke();
    ctx.textAlign = 'center';
    ctx.fillStyle = medals[i] || T.accent;
    ctx.font = `700 10.5px ${FONT_NUM}`;
    ctx.fillText(String(i + 1), x + 31, ry - 0.5);
    ctx.textAlign = 'left';

    // Model label & right stat
    const rightTxt = `${fmtTok(m.tokens)} · ${m.share}%`;
    ctx.font = `600 12.5px ${FONT_MONO}`;
    const rw = ctx.measureText(rightTxt).width;
    ctx.fillStyle = T.fgSub;
    ctx.textAlign = 'right';
    ctx.fillText(rightTxt, x + w - 22, ry);
    ctx.textAlign = 'left';

    ctx.fillStyle = T.fg;
    ctx.font = `600 13.5px ${FONT_MONO}`;
    ctx.fillText(fitText(ctx, m.model, barW - rw - 38), x + 48, ry);

    // Gradient bar
    roundRectPath(ctx, x + 22, ry + 10, barW, 8, 4);
    ctx.fillStyle = T.track;
    ctx.fill();
    const fillW = Math.max(10, barW * Math.min(1, (m.share || 0) / topShare));
    const bGrad = ctx.createLinearGradient(x + 22, 0, x + 22 + fillW, 0);
    if (i === 0) {
      bGrad.addColorStop(0, T.accent);
      bGrad.addColorStop(1, T.accent2);
    } else if (i === 1) {
      bGrad.addColorStop(0, T.accent2);
      bGrad.addColorStop(1, T.accent3);
    } else {
      bGrad.addColorStop(0, T.green);
      bGrad.addColorStop(1, T.accent);
    }
    roundRectPath(ctx, x + 22, ry + 10, fillW, 8, 4);
    ctx.fillStyle = bGrad;
    ctx.fill();
  });
}

function drawProjectsAndToolsBlock(ctx, x, y, w, h, data, maxProj, T) {
  drawGlassCard(ctx, x, y, w, h, 20, T);
  ctx.fillStyle = T.fg;
  ctx.font = `700 16.5px ${FONT_UI}`;
  ctx.fillText('主力项目与工具生态', x + 20, y + 34);

  const projs = (data.topProjects || []).slice(0, maxProj);
  let curY = y + 60;
  projs.forEach((p, i) => {
    const rightTxt = data.redacted ? `${p.share}%` : `${fmtTok(p.tokens)} (${p.share}%)`;
    ctx.font = `500 11.5px ${FONT_MONO}`;
    const rw = ctx.measureText(rightTxt).width;
    ctx.fillStyle = T.fgSub;
    ctx.textAlign = 'right';
    ctx.fillText(rightTxt, x + w - 20, curY);
    ctx.textAlign = 'left';

    ctx.fillStyle = T.fg;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText(fitText(ctx, `${i + 1}. ${p.project}`, w - rw - 54), x + 20, curY);
    curY += 26;
  });

  // Tool ecosystem stacked bar near bottom
  const tools = (data.topTools || []).slice(0, 4);
  const barY = y + h - 56;
  const barW = w - 40;
  ctx.fillStyle = T.fgDim;
  ctx.font = `600 11px ${FONT_UI}`;
  ctx.fillText('工具分布占比', x + 20, barY - 10);

  const colors = [T.accent, T.accent2, T.green, T.amber];
  const totShare = Math.max(1, tools.reduce((a, b) => a + (b.share || 0), 0));
  ctx.save();
  roundRectPath(ctx, x + 20, barY, barW, 10, 5);
  ctx.clip();
  let ox = x + 20;
  tools.forEach((tl, idx) => {
    const sw = ((tl.share || 0) / totShare) * barW;
    ctx.fillStyle = colors[idx % colors.length];
    ctx.fillRect(ox, barY, Math.max(2, sw), 10);
    ox += sw;
  });
  ctx.restore();

  // Legend row
  let lx = x + 20;
  const legY = barY + 28;
  tools.forEach((tl, idx) => {
    const txt = `${tl.tool} ${tl.share}%`;
    ctx.font = `500 11px ${FONT_UI}`;
    const itemW = 12 + ctx.measureText(txt).width + 12;
    if (lx + itemW > x + w - 12) return;
    ctx.beginPath();
    ctx.arc(lx + 4, legY - 3.5, 4, 0, Math.PI * 2);
    ctx.fillStyle = colors[idx % colors.length];
    ctx.fill();
    ctx.fillStyle = T.fgSub;
    ctx.fillText(txt, lx + 12, legY);
    lx += itemW;
  });
}

function drawRhythmAndHeatmapBlock(ctx, x, y, w, h, act, timePersona, T) {
  drawGlassCard(ctx, x, y, w, h, 20, T);
  ctx.fillStyle = T.fg;
  ctx.font = `700 16.5px ${FONT_UI}`;
  ctx.fillText('24h 编码节律', x + 20, y + 34);
  ctx.fillStyle = T.accent;
  ctx.font = `600 11.5px ${FONT_UI}`;
  ctx.textAlign = 'right';
  ctx.fillText(`${timePersona || ''} · ${String(act.peakHour ?? 14).padStart(2, '0')}:00`, x + w - 20, y + 34);
  ctx.textAlign = 'left';

  const hourly = act.hourly || new Array(24).fill(0);
  const maxH = Math.max(1, ...hourly);
  const chartX = x + 20;
  const chartW = w - 40;
  const chartTop = y + 58;
  const chartH = Math.max(60, h - 140);
  const step = chartW / 24;
  const bw = Math.max(4, step - 4);

  hourly.forEach((v, hr) => {
    const bh = Math.max(4, (v / maxH) * chartH);
    const bx = chartX + hr * step + 2;
    const by = chartTop + chartH - bh;
    const isPeak = hr === act.peakHour;
    roundRectPath(ctx, bx, by, bw, bh, Math.min(4, bw / 2));
    if (isPeak) {
      const pg = ctx.createLinearGradient(0, by, 0, by + bh);
      pg.addColorStop(0, T.accent3);
      pg.addColorStop(1, T.accent);
      ctx.fillStyle = pg;
      ctx.globalAlpha = 1;
    } else {
      ctx.fillStyle = v > 0 ? T.accent2 : T.track;
      ctx.globalAlpha = v > 0 ? 0.35 + 0.45 * (v / maxH) : 1;
    }
    ctx.fill();
    ctx.globalAlpha = 1;
    if (hr % 6 === 0) {
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 10px ${FONT_MONO}`;
      ctx.fillText(`${String(hr).padStart(2, '0')}`, bx, chartTop + chartH + 14);
    }
  });

  // 30-day mini heatmap strip at bottom
  const series = (act.dailySeries || []).slice(-30);
  const hmY = y + h - 42;
  ctx.fillStyle = T.fgDim;
  ctx.font = `600 11px ${FONT_UI}`;
  ctx.fillText('近 30 天活跃热力带', x + 20, hmY - 8);

  const count = series.length || 30;
  const maxD = Math.max(1, ...series.map(d => d.tokens || 0));
  const gap = 3;
  const cellW = (chartW - gap * (count - 1)) / count;
  for (let i = 0; i < count; i++) {
    const val = series[i]?.tokens || 0;
    const ratio = val > 0 ? Math.max(0.22, val / maxD) : 0;
    roundRectPath(ctx, chartX + i * (cellW + gap), hmY, cellW, 14, 3);
    if (ratio === 0) {
      ctx.fillStyle = T.track;
      ctx.globalAlpha = 1;
    } else {
      ctx.fillStyle = ratio > 0.72 ? T.accent : T.green;
      ctx.globalAlpha = 0.35 + 0.65 * ratio;
    }
    ctx.fill();
    ctx.globalAlpha = 1;
  }
}

function drawFooter(ctx, W, H, pad, signature, T) {
  const fy = H - 36;
  ctx.strokeStyle = T.cardBorder;
  ctx.lineWidth = 1;
  ctx.beginPath();
  ctx.moveTo(pad, fy - 24);
  ctx.lineTo(W - pad, fy - 24);
  ctx.stroke();

  drawBrandMark(ctx, pad, fy - 14, 22);
  ctx.fillStyle = T.fg;
  ctx.font = `700 13.5px ${FONT_UI}`;
  ctx.fillText('Token Monitor v5.0', pad + 30, fy + 2);
  ctx.fillStyle = T.fgDim;
  ctx.font = `500 12px ${FONT_UI}`;
  ctx.fillText('· 100% 本地统计 · 隐私零上传', pad + 166, fy + 2);

  if (signature) {
    ctx.textAlign = 'right';
    ctx.fillStyle = T.accent;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText(fitText(ctx, signature, 280), W - pad, fy + 2);
    ctx.textAlign = 'left';
  }
}

function buildFunFactLine(data) {
  const hl = data.highlights || {};
  const parts = [];
  if (hl.bookCount >= 1) parts.push(`约等于通读 ${hl.bookCount} 本《三体》级长篇`);
  if (!data.redacted && hl.coffeeCount >= 1) parts.push(`缓存省下约 ${hl.coffeeCount} 杯精品咖啡`);
  if (hl.avgDailyTokens > 0) parts.push(`日均 ${fmtTok(hl.avgDailyTokens)} Tokens`);
  return parts.join('  ·  ');
}

function drawWrappedCard(data) {
  const canvas = document.getElementById('wrappedCanvas');
  if (!canvas || !data) return;
  const themeKey = document.getElementById('wrappedTheme')?.value || 'midnight';
  const layout = document.getElementById('wrappedLayout')?.value || 'portrait';
  const scale = Number(document.getElementById('wrappedScale')?.value || 3) === 2 ? 2 : 3;
  const showFun = document.getElementById('wrappedFunFact')?.checked !== false;
  const signature = (document.getElementById('wrappedSignature')?.value || '').trim();
  const T = THEMES[themeKey] || THEMES.midnight;

  const dims = layout === 'landscape'
    ? { W: 1280, H: 720 }
    : (layout === 'square' ? { W: 1020, H: 1020 } : { W: 900, H: 1200 });
  const { W, H } = dims;
  const physW = Math.round(W * scale);
  const physH = Math.round(H * scale);
  canvas.width = physW;
  canvas.height = physH;

  const metaBadge = document.getElementById('wrappedMetaBadge');
  if (metaBadge) metaBadge.textContent = `${physW} × ${physH} · ${scale}x 超清`;

  const ctx = canvas.getContext('2d');
  ctx.setTransform(scale, 0, 0, scale, 0, 0);
  ctx.imageSmoothingEnabled = true;
  ctx.imageSmoothingQuality = 'high';

  drawBackdrop(ctx, W, H, T);

  const tot = data.totals || {};
  const act = data.activity || {};
  const git = data.git || {};
  const hl = data.highlights || {};
  const funLine = showFun ? buildFunFactLine(data) : '';
  const tokParts = splitTokensLabel(tot.tokens || 0);

  if (layout === 'portrait') {
    const pad = 48;
    // Hero Header
    drawPill(ctx, pad, pad, `TOKEN MONITOR WRAPPED · ${data.periodLabel || ''}`, T);
    ctx.font = `800 48px ${FONT_UI}`;
    fillGradientText(ctx, data.titleBadge || 'AI 编程战报', pad, pad + 90, T.fg, T.accent, W - pad * 2 - 140);
    ctx.fillStyle = T.fgSub;
    ctx.font = `500 15px ${FONT_MONO}`;
    const rangeTxt = `${data.range?.start || '-'}  →  ${data.range?.end || '-'}${data.redacted ? '  ·  已脱敏' : ''}`;
    ctx.fillText(rangeTxt, pad, pad + 124);
    if (funLine) {
      ctx.fillStyle = T.accent;
      ctx.font = `600 13px ${FONT_UI}`;
      ctx.fillText(fitText(ctx, funLine, W - pad * 2 - 140), pad, pad + 150);
    }
    drawStreakRing(ctx, W - pad - 56, pad + 68, 48, act.activeDays || 0, act.longestStreak || 0, T);

    // 2x2 KPI Cards
    const kpiTop = pad + 178;
    const gap = 18;
    const cw = (W - pad * 2 - gap) / 2;
    const ch = 148;

    // 1. Tokens
    drawGlassCard(ctx, pad, kpiTop, cw, ch, 20, T, T.glow1);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13.5px ${FONT_UI}`;
    ctx.fillText('总 Token 消耗', pad + 22, kpiTop + 34);
    drawBigStat(ctx, tokParts.num, tokParts.unit, pad + 22, kpiTop + 92, 46, T.accent3, T.accent, T.accent);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 12.5px ${FONT_UI}`;
    ctx.fillText(`${fmtNum(tot.requests || 0)} 次调用  ·  峰值 ${act.peakDay || '-'}`, pad + 22, kpiTop + 124);

    // 2. Cache efficiency + mix bar
    const c2x = pad + cw + gap;
    drawGlassCard(ctx, c2x, kpiTop, cw, ch, 20, T, T.glow3);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13.5px ${FONT_UI}`;
    ctx.fillText('缓存命中率', c2x + 22, kpiTop + 34);
    drawBigStat(ctx, String(tot.cacheHitRate || 0), '%', c2x + 22, kpiTop + 90, 44, T.green, T.accent3, T.green);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 12px ${FONT_UI}`;
    ctx.fillText(data.redacted ? '绿=缓存读取 · 蓝=新输入 · 紫=输出' : `缓存已省下 ${fmtCny(tot.cacheSavingsCny || 0)}`, c2x + 22, kpiTop + 112);
    drawTokenMixBar(ctx, c2x + 22, kpiTop + 124, cw - 44, 7, tot, T);

    // 3. Cost or Peak Streak
    const kpiR2 = kpiTop + ch + gap;
    drawGlassCard(ctx, pad, kpiR2, cw, ch, 20, T, T.glow2);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13.5px ${FONT_UI}`;
    ctx.fillText(data.redacted ? '最长连续活跃' : '估算总花费', pad + 22, kpiR2 + 34);
    if (data.redacted) {
      drawBigStat(ctx, String(act.longestStreak || 0), '天', pad + 22, kpiR2 + 92, 46, T.accent2, T.accent, T.accent2);
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 12.5px ${FONT_UI}`;
      ctx.fillText(`高峰日 ${act.peakDay || '-'}`, pad + 22, kpiR2 + 124);
    } else {
      drawBigStat(ctx, fmtCny(tot.costCny || 0), '', pad + 22, kpiR2 + 92, 40, T.accent2, T.accent, T.accent2);
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 12.5px ${FONT_UI}`;
      const kloc = hl.costPerKloc != null ? `每千行新增 ¥${hl.costPerKloc}` : `连续活跃 ${act.longestStreak || 0} 天`;
      ctx.fillText(kloc, pad + 22, kpiR2 + 124);
    }

    // 4. Git ROI
    drawGlassCard(ctx, c2x, kpiR2, cw, ch, 20, T);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13.5px ${FONT_UI}`;
    ctx.fillText('Git 真实产出', c2x + 22, kpiR2 + 34);
    drawBigStat(ctx, fmtNum(git.commits || 0), 'Commits', c2x + 22, kpiR2 + 92, 42, T.fg, T.accent, T.fgSub);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 12.5px ${FONT_MONO}`;
    ctx.fillText(`+${fmtNum(git.linesAdded || 0)}  /  -${fmtNum(git.linesDeleted || 0)} 行`, c2x + 22, kpiR2 + 124);

    // Top Models Card
    const modY = kpiR2 + ch + gap;
    const modH = 290;
    drawModelsBlock(ctx, pad, modY, W - pad * 2, modH, data.topModels || [], 4, T);

    // Bottom 2-column cards: Projects & Tools | 24h Rhythm & 30d Heatmap
    const botY = modY + modH + gap;
    const botH = 256;
    drawProjectsAndToolsBlock(ctx, pad, botY, cw, botH, data, 4, T);
    drawRhythmAndHeatmapBlock(ctx, c2x, botY, cw, botH, act, data.timePersona, T);

    drawFooter(ctx, W, H, pad, signature, T);
  } else if (layout === 'landscape') {
    const pad = 44;
    // Compact Hero
    drawPill(ctx, pad, pad - 6, `TOKEN MONITOR WRAPPED · ${data.periodLabel || ''}`, T);
    ctx.font = `800 40px ${FONT_UI}`;
    fillGradientText(ctx, data.titleBadge || 'AI 编程战报', pad, pad + 68, T.fg, T.accent, 680);
    ctx.fillStyle = T.fgSub;
    ctx.font = `500 13.5px ${FONT_MONO}`;
    ctx.fillText(`${data.range?.start || '-'} → ${data.range?.end || '-'}${data.redacted ? ' · 已脱敏' : ''}`, pad, pad + 96);

    if (funLine) {
      ctx.textAlign = 'right';
      ctx.fillStyle = T.accent;
      ctx.font = `600 13px ${FONT_UI}`;
      ctx.fillText(fitText(ctx, funLine, 480), W - pad, pad + 62);
      ctx.fillStyle = T.fgSub;
      ctx.font = `500 12.5px ${FONT_UI}`;
      ctx.fillText(`活跃 ${act.activeDays || 0} 天 · 最长连击 ${act.longestStreak || 0} 天 · ${data.timePersona || ''}`, W - pad, pad + 88);
      ctx.textAlign = 'left';
    }

    // 4-Column KPI Row
    const kpiTop = pad + 120;
    const gap = 16;
    const cw = (W - pad * 2 - gap * 3) / 4;
    const ch = 128;

    drawGlassCard(ctx, pad, kpiTop, cw, ch, 18, T, T.glow1);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 12.5px ${FONT_UI}`;
    ctx.fillText('总 Token 消耗', pad + 18, kpiTop + 30);
    drawBigStat(ctx, tokParts.num, tokParts.unit, pad + 18, kpiTop + 82, 38, T.accent3, T.accent, T.accent);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 11.5px ${FONT_UI}`;
    ctx.fillText(`${fmtNum(tot.requests || 0)} 次调用`, pad + 18, kpiTop + 109);

    const x2 = pad + cw + gap;
    drawGlassCard(ctx, x2, kpiTop, cw, ch, 18, T, T.glow3);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 12.5px ${FONT_UI}`;
    ctx.fillText('缓存命中率', x2 + 18, kpiTop + 30);
    drawBigStat(ctx, String(tot.cacheHitRate || 0), '%', x2 + 18, kpiTop + 82, 38, T.green, T.accent3, T.green);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 11.5px ${FONT_UI}`;
    ctx.fillText(data.redacted ? '缓存高效复用' : `省下 ${fmtCny(tot.cacheSavingsCny || 0)}`, x2 + 18, kpiTop + 109);

    const x3 = pad + (cw + gap) * 2;
    drawGlassCard(ctx, x3, kpiTop, cw, ch, 18, T, T.glow2);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 12.5px ${FONT_UI}`;
    ctx.fillText(data.redacted ? '最长连续活跃' : '估算总花费', x3 + 18, kpiTop + 30);
    if (data.redacted) {
      drawBigStat(ctx, String(act.longestStreak || 0), '天', x3 + 18, kpiTop + 82, 38, T.accent2, T.accent, T.accent2);
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 11.5px ${FONT_UI}`;
      ctx.fillText(`峰值 ${act.peakDay || '-'}`, x3 + 18, kpiTop + 109);
    } else {
      drawBigStat(ctx, fmtCny(tot.costCny || 0), '', x3 + 18, kpiTop + 82, 34, T.accent2, T.accent, T.accent2);
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 11.5px ${FONT_UI}`;
      ctx.fillText(hl.costPerKloc != null ? `¥${hl.costPerKloc} / 千行新增` : `连续 ${act.longestStreak || 0} 天`, x3 + 18, kpiTop + 109);
    }

    const x4 = pad + (cw + gap) * 3;
    drawGlassCard(ctx, x4, kpiTop, cw, ch, 18, T);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 12.5px ${FONT_UI}`;
    ctx.fillText('Git 真实产出', x4 + 18, kpiTop + 30);
    drawBigStat(ctx, fmtNum(git.commits || 0), 'Commits', x4 + 18, kpiTop + 82, 36, T.fg, T.accent, T.fgSub);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 11.5px ${FONT_MONO}`;
    ctx.fillText(`+${fmtNum(git.linesAdded || 0)} / -${fmtNum(git.linesDeleted || 0)}`, x4 + 18, kpiTop + 109);

    // 3-Column Bottom Row
    const rowY = kpiTop + ch + gap;
    const rowH = 304;
    const col1W = Math.round((W - pad * 2 - gap * 2) * 0.38);
    const col2W = Math.round((W - pad * 2 - gap * 2) * 0.30);
    const col3W = W - pad * 2 - gap * 2 - col1W - col2W;
    drawModelsBlock(ctx, pad, rowY, col1W, rowH, data.topModels || [], 4, T);
    drawProjectsAndToolsBlock(ctx, pad + col1W + gap, rowY, col2W, rowH, data, 4, T);
    drawRhythmAndHeatmapBlock(ctx, pad + col1W + col2W + gap * 2, rowY, col3W, rowH, act, data.timePersona, T);

    drawFooter(ctx, W, H, pad, signature, T);
  } else {
    // Square 1020 x 1020
    const pad = 46;
    drawPill(ctx, pad, pad, `TOKEN MONITOR WRAPPED · ${data.periodLabel || ''}`, T);
    ctx.font = `800 44px ${FONT_UI}`;
    fillGradientText(ctx, data.titleBadge || 'AI 编程战报', pad, pad + 86, T.fg, T.accent, W - pad * 2 - 140);
    ctx.fillStyle = T.fgSub;
    ctx.font = `500 14px ${FONT_MONO}`;
    ctx.fillText(`${data.range?.start || '-'} → ${data.range?.end || '-'}${data.redacted ? ' · 已脱敏' : ''}`, pad, pad + 116);
    if (funLine) {
      ctx.fillStyle = T.accent;
      ctx.font = `600 13px ${FONT_UI}`;
      ctx.fillText(fitText(ctx, funLine, W - pad * 2 - 140), pad, pad + 140);
    }
    drawStreakRing(ctx, W - pad - 54, pad + 64, 46, act.activeDays || 0, act.longestStreak || 0, T);

    const kpiTop = pad + 166;
    const gap = 16;
    const cw = (W - pad * 2 - gap) / 2;
    const ch = 132;

    drawGlassCard(ctx, pad, kpiTop, cw, ch, 18, T, T.glow1);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText('总 Token 消耗', pad + 20, kpiTop + 32);
    drawBigStat(ctx, tokParts.num, tokParts.unit, pad + 20, kpiTop + 86, 42, T.accent3, T.accent, T.accent);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 12px ${FONT_UI}`;
    ctx.fillText(`${fmtNum(tot.requests || 0)} 次调用`, pad + 20, kpiTop + 114);

    const c2x = pad + cw + gap;
    drawGlassCard(ctx, c2x, kpiTop, cw, ch, 18, T, T.glow3);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText('缓存命中率', c2x + 20, kpiTop + 32);
    drawBigStat(ctx, String(tot.cacheHitRate || 0), '%', c2x + 20, kpiTop + 84, 42, T.green, T.accent3, T.green);
    drawTokenMixBar(ctx, c2x + 20, kpiTop + 106, cw - 40, 7, tot, T);

    const r2 = kpiTop + ch + gap;
    drawGlassCard(ctx, pad, r2, cw, ch, 18, T, T.glow2);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText(data.redacted ? '最长连续活跃' : '估算总花费', pad + 20, r2 + 32);
    if (data.redacted) {
      drawBigStat(ctx, String(act.longestStreak || 0), '天', pad + 20, r2 + 86, 42, T.accent2, T.accent, T.accent2);
    } else {
      drawBigStat(ctx, fmtCny(tot.costCny || 0), '', pad + 20, r2 + 86, 36, T.accent2, T.accent, T.accent2);
      ctx.fillStyle = T.fgDim;
      ctx.font = `500 12px ${FONT_UI}`;
      ctx.fillText(`缓存省下 ${fmtCny(tot.cacheSavingsCny || 0)}`, pad + 20, r2 + 114);
    }

    drawGlassCard(ctx, c2x, r2, cw, ch, 18, T);
    ctx.fillStyle = T.fgSub;
    ctx.font = `600 13px ${FONT_UI}`;
    ctx.fillText('Git 真实产出', c2x + 20, r2 + 32);
    drawBigStat(ctx, fmtNum(git.commits || 0), 'Commits', c2x + 20, r2 + 86, 40, T.fg, T.accent, T.fgSub);
    ctx.fillStyle = T.fgDim;
    ctx.font = `500 12px ${FONT_MONO}`;
    ctx.fillText(`+${fmtNum(git.linesAdded || 0)} / -${fmtNum(git.linesDeleted || 0)}`, c2x + 20, r2 + 114);

    const botY = r2 + ch + gap;
    const botH = 408;
    const leftTopH = 228;
    drawModelsBlock(ctx, pad, botY, cw, leftTopH, data.topModels || [], 3, T);
    drawProjectsAndToolsBlock(ctx, pad, botY + leftTopH + gap, cw, botH - leftTopH - gap, data, 2, T);
    drawRhythmAndHeatmapBlock(ctx, c2x, botY, cw, botH, act, data.timePersona, T);

    drawFooter(ctx, W, H, pad, signature, T);
  }
}

async function refreshWrapped() {
  const period = document.getElementById('wrappedPeriod')?.value || 'month';
  const redact = Boolean(document.getElementById('wrappedRedact')?.checked);
  const data = await api.getWrappedStats(period, redact);
  if (data && data.totals) {
    wrappedCache = data;
    drawWrappedCard(data);
  }
}

function syncSwatches(activeTheme) {
  document.querySelectorAll('#wrappedThemeSwatches .theme-swatch').forEach(btn => {
    btn.classList.toggle('active', btn.dataset.theme === activeTheme);
  });
}

export function initWrappedUi() {
  const redraw = () => {
    if (wrappedCache) drawWrappedCard(wrappedCache);
  };
  document.getElementById('wrappedPeriod')?.addEventListener('change', refreshWrapped);
  document.getElementById('wrappedRedact')?.addEventListener('change', refreshWrapped);
  document.getElementById('wrappedTheme')?.addEventListener('change', e => {
    syncSwatches(e.target.value);
    redraw();
  });
  document.getElementById('wrappedThemeSwatches')?.addEventListener('click', e => {
    const btn = e.target.closest('.theme-swatch[data-theme]');
    if (!btn) return;
    const sel = document.getElementById('wrappedTheme');
    if (sel) sel.value = btn.dataset.theme;
    syncSwatches(btn.dataset.theme);
    redraw();
  });
  document.getElementById('wrappedLayout')?.addEventListener('change', redraw);
  document.getElementById('wrappedScale')?.addEventListener('change', redraw);
  document.getElementById('wrappedFunFact')?.addEventListener('change', redraw);
  document.getElementById('wrappedSignature')?.addEventListener('input', redraw);

  document.getElementById('btnWrappedExport')?.addEventListener('click', () => {
    const canvas = document.getElementById('wrappedCanvas');
    if (!canvas) return;
    const period = document.getElementById('wrappedPeriod')?.value || 'month';
    const layout = document.getElementById('wrappedLayout')?.value || 'portrait';
    const scale = Number(document.getElementById('wrappedScale')?.value || 3) === 2 ? 2 : 3;
    const link = document.createElement('a');
    link.download = `token-monitor-wrapped-${period}-${layout}-${scale}x.png`;
    link.href = canvas.toDataURL('image/png');
    link.click();
    setActionMsg(`已导出 ${canvas.width}×${canvas.height} 超清 PNG`);
  });

  document.getElementById('btnWrappedCopy')?.addEventListener('click', () => {
    const canvas = document.getElementById('wrappedCanvas');
    if (!canvas || typeof canvas.toBlob !== 'function') {
      setActionMsg('当前环境不支持复制图片，请点击「下载超清 PNG」', true);
      return;
    }
    canvas.toBlob(async blob => {
      try {
        if (blob && typeof ClipboardItem !== 'undefined' && navigator.clipboard?.write) {
          await navigator.clipboard.write([new ClipboardItem({ 'image/png': blob })]);
          setActionMsg(`已复制 ${canvas.width}×${canvas.height} 超清图到剪贴板`);
        } else {
          setActionMsg('剪贴板不支持图片写入，请点击「下载超清 PNG」', true);
        }
      } catch (_) {
        setActionMsg('复制失败，请点击「下载超清 PNG」保存', true);
      }
    }, 'image/png');
  });
}

export function onViewActivatedWrapped(view) {
  if (view === 'wrapped') {
    refreshWrapped();
  }
}
