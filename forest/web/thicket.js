// 2D Interactive Forest Map ("Чаща") — High-DPI Canvas with Folder & Semantic layouts

export const SPECIES_STYLE = {
  pdf:     { color: '#1f6f43', label: 'Ель · PDF', shape: 'tri' },
  text:    { color: '#3b8252', label: 'Дуб · Документы', shape: 'circle' },
  table:   { color: '#6ba353', label: 'Берёза · Таблицы', shape: 'circle' },
  slides:  { color: '#c4792b', label: 'Клён · Презентации', shape: 'diamond' },
  image:   { color: '#2b7a78', label: 'Кипарис · Изображения', shape: 'tall' },
  cad:     { color: '#2b5b84', label: 'Лиственница · CAD/BIM', shape: 'tri' },
  code:    { color: '#536b88', label: 'Сосна · Код', shape: 'tri' },
  media:   { color: '#8c5288', label: 'Осина · Медиа', shape: 'circle' },
  archive: { color: '#7d6b52', label: 'Пень · Архивы', shape: 'square' },
  other:   { color: '#6d7f6c', label: 'Можжевельник · Прочее', shape: 'circle' },
};

export class ThicketView {
  constructor(canvas, tooltip, callbacks) {
    this.canvas = canvas;
    this.ctx = canvas.getContext('2d');
    this.tooltip = tooltip;
    this.cb = callbacks;

    this.forest = { groves: [], semantic_groves: [], trees: [], extent: 100, semantic_extent: 100 };
    this.layoutMode = 'folders'; // 'folders' | 'semantic'
    this.hitMap = new Map();
    this.hitList = [];
    this.filterActive = false;
    this.selectedId = null;
    this.hoveredTree = null;

    this.cam = { x: 0, z: 0, zoom: 1 };
    this.dragging = false;
    this.dragMoved = false;
    this.lastMouse = { x: 0, y: 0 };
    this.rafPending = false;

    this._bindEvents();
  }

  tx(t) { return this.layoutMode === 'semantic' ? t.sx : t.x; }
  tz(t) { return this.layoutMode === 'semantic' ? t.scz : t.z; }
  activeGroves() {
    if (this.layoutMode === 'semantic' && this.forest.semantic_groves?.length) {
      return this.forest.semantic_groves;
    }
    return this.forest.groves || [];
  }
  activeExtent() {
    return this.layoutMode === 'semantic'
      ? (this.forest.semantic_extent || this.forest.extent || 100)
      : (this.forest.extent || 100);
  }

  setForest(forest) {
    this.forest = forest;
    this.resetView();
  }

  setLayoutMode(mode) {
    this.layoutMode = mode;
    this.resetView();
  }

  setSearchHits(hits, isFiltered) {
    this.hitMap.clear();
    this.hitList = hits || [];
    this.filterActive = isFiltered;
    this.hitList.forEach((h, idx) => this.hitMap.set(h.id, idx));
    this.requestRender();
  }

  setSelected(id) {
    this.selectedId = id;
    this.requestRender();
  }

  focusPoint(x, z, targetZoom = null) {
    this.cam.x = x;
    this.cam.z = z;
    if (targetZoom) this.cam.zoom = targetZoom;
    this.requestRender();
  }

  focusHits() {
    if (!this.hitList.length) {
      this.resetView();
      return;
    }
    let minX = Infinity, maxX = -Infinity, minZ = Infinity, maxZ = -Infinity;
    for (const h of this.hitList.slice(0, 60)) {
      const hx = this.layoutMode === 'semantic' ? h.sx : h.x;
      const hz = this.layoutMode === 'semantic' ? h.scz : h.z;
      if (hx < minX) minX = hx;
      if (hx > maxX) maxX = hx;
      if (hz < minZ) minZ = hz;
      if (hz > maxZ) maxZ = hz;
    }
    const cx = (minX + maxX) / 2;
    const cz = (minZ + maxZ) / 2;
    const span = Math.max(24, maxX - minX, maxZ - minZ);
    const w = this.canvas.clientWidth || 800;
    const h = this.canvas.clientHeight || 600;
    this.cam.x = cx;
    this.cam.z = cz;
    this.cam.zoom = Math.min(18, Math.max(1.2, (Math.min(w, h) * 0.72) / span));
    this.requestRender();
  }

  resetView() {
    const w = this.canvas.clientWidth || 800;
    const h = this.canvas.clientHeight || 600;
    const ext = Math.max(60, this.activeExtent());
    this.cam.x = 0;
    this.cam.z = 0;
    this.cam.zoom = (Math.min(w, h) * 0.44) / ext;
    this.requestRender();
  }

  zoomBy(factor) {
    this.cam.zoom = Math.max(0.4, Math.min(40, this.cam.zoom * factor));
    this.requestRender();
  }

  worldToScreen(wx, wz) {
    const w = this.canvas.clientWidth;
    const h = this.canvas.clientHeight;
    return {
      x: w / 2 + (wx - this.cam.x) * this.cam.zoom,
      y: h / 2 + (wz - this.cam.z) * this.cam.zoom,
    };
  }

  screenToWorld(sx, sy) {
    const w = this.canvas.clientWidth;
    const h = this.canvas.clientHeight;
    return {
      x: this.cam.x + (sx - w / 2) / this.cam.zoom,
      z: this.cam.z + (sy - h / 2) / this.cam.zoom,
    };
  }

  resize() {
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const w = this.canvas.clientWidth;
    const h = this.canvas.clientHeight;
    if (!w || !h) return;
    this.canvas.width = Math.round(w * dpr);
    this.canvas.height = Math.round(h * dpr);
    this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    this.requestRender();
  }

  requestRender() {
    if (this.rafPending) return;
    this.rafPending = true;
    requestAnimationFrame(() => {
      this.rafPending = false;
      this.render();
    });
  }

  _pickTree(sx, sy) {
    const world = this.screenToWorld(sx, sy);
    const hitRadius = Math.max(1.8, 9 / this.cam.zoom);
    const r2 = hitRadius * hitRadius;
    let best = null;
    let bestD = r2;
    for (const t of this.forest.trees) {
      const dx = this.tx(t) - world.x;
      const dz = this.tz(t) - world.z;
      const d = dx * dx + dz * dz;
      if (d < bestD) {
        if (!best || (this.hitMap.has(t.id) && !this.hitMap.has(best.id)) || d < bestD * 0.7) {
          best = t;
          bestD = d;
        }
      }
    }
    return best;
  }

  _bindEvents() {
    this.canvas.addEventListener('mousedown', (e) => {
      this.dragging = true;
      this.dragMoved = false;
      this.lastMouse = { x: e.clientX, y: e.clientY };
    });

    window.addEventListener('mouseup', () => {
      this.dragging = false;
    });

    this.canvas.addEventListener('mousemove', (e) => {
      const rect = this.canvas.getBoundingClientRect();
      const sx = e.clientX - rect.left;
      const sy = e.clientY - rect.top;

      if (this.dragging) {
        const dx = e.clientX - this.lastMouse.x;
        const dy = e.clientY - this.lastMouse.y;
        if (Math.abs(dx) > 2 || Math.abs(dy) > 2) this.dragMoved = true;
        this.cam.x -= dx / this.cam.zoom;
        this.cam.z -= dy / this.cam.zoom;
        this.lastMouse = { x: e.clientX, y: e.clientY };
        this.tooltip.classList.add('hidden');
        this.requestRender();
        return;
      }

      const picked = this._pickTree(sx, sy);
      if (picked !== this.hoveredTree) {
        this.hoveredTree = picked;
        this.requestRender();
      }
      if (picked) {
        const st = SPECIES_STYLE[picked.s] || SPECIES_STYLE.other;
        const dup = picked.dc > 1 ? ` · ×${picked.dc} дублей` : '';
        const ocr = picked.ts === 'ocr' ? ' · OCR' : '';
        this.tooltip.innerHTML = `<strong>${escapeHtml(picked.n)}</strong><span>${st.label} · ${escapeHtml(picked.g)} · ${fmtBytes(picked.sz)}${dup}${ocr}</span>`;
        this.tooltip.style.left = `${Math.min(rect.width - 260, sx + 14)}px`;
        this.tooltip.style.top = `${Math.max(10, sy - 46)}px`;
        this.tooltip.classList.remove('hidden');
      } else {
        this.tooltip.classList.add('hidden');
      }
    });

    this.canvas.addEventListener('mouseleave', () => {
      this.hoveredTree = null;
      this.tooltip.classList.add('hidden');
      this.requestRender();
    });

    this.canvas.addEventListener('click', (e) => {
      if (this.dragMoved) return;
      const rect = this.canvas.getBoundingClientRect();
      const picked = this._pickTree(e.clientX - rect.left, e.clientY - rect.top);
      if (picked && this.cb.onSelect) {
        this.cb.onSelect(picked.id);
      }
    });

    this.canvas.addEventListener('dblclick', (e) => {
      const rect = this.canvas.getBoundingClientRect();
      const picked = this._pickTree(e.clientX - rect.left, e.clientY - rect.top);
      if (picked && this.cb.onEnter3D) {
        this.cb.onEnter3D(picked);
      }
    });

    this.canvas.addEventListener('wheel', (e) => {
      e.preventDefault();
      const rect = this.canvas.getBoundingClientRect();
      const sx = e.clientX - rect.left;
      const sy = e.clientY - rect.top;
      const before = this.screenToWorld(sx, sy);
      const factor = e.deltaY < 0 ? 1.18 : 1 / 1.18;
      this.cam.zoom = Math.max(0.4, Math.min(45, this.cam.zoom * factor));
      const after = this.screenToWorld(sx, sy);
      this.cam.x += before.x - after.x;
      this.cam.z += before.z - after.z;
      this.requestRender();
    }, { passive: false });
  }

  render() {
    const ctx = this.ctx;
    const w = this.canvas.clientWidth;
    const h = this.canvas.clientHeight;
    if (!w || !h) return;

    ctx.clearRect(0, 0, w, h);
    const groves = this.activeGroves();

    // 1. Subtle topographic grove clearings
    for (const g of groves) {
      const p = this.worldToScreen(g.x, g.z);
      const r = g.radius * this.cam.zoom;
      if (p.x + r < -40 || p.x - r > w + 40 || p.y + r < -40 || p.y - r > h + 40) continue;

      ctx.beginPath();
      ctx.arc(p.x, p.y, r + 4, 0, Math.PI * 2);
      ctx.fillStyle = this.layoutMode === 'semantic'
        ? 'rgba(242, 250, 246, 0.78)'
        : 'rgba(250, 251, 246, 0.72)';
      ctx.fill();
      ctx.lineWidth = 1;
      ctx.strokeStyle = this.layoutMode === 'semantic'
        ? 'rgba(43, 122, 120, 0.42)'
        : 'rgba(181, 198, 169, 0.75)';
      ctx.stroke();

      if (r > 36) {
        ctx.beginPath();
        ctx.arc(p.x, p.y, r * 0.65, 0, Math.PI * 2);
        ctx.strokeStyle = 'rgba(181, 198, 169, 0.28)';
        ctx.stroke();
      }
    }

    // 2. Search trail connecting top hits
    if (this.filterActive && this.hitList.length > 1) {
      const trail = this.hitList.slice(0, 25);
      ctx.save();
      ctx.beginPath();
      trail.forEach((hit, i) => {
        const hx = this.layoutMode === 'semantic' ? hit.sx : hit.x;
        const hz = this.layoutMode === 'semantic' ? hit.scz : hit.z;
        const p = this.worldToScreen(hx, hz);
        if (i === 0) ctx.moveTo(p.x, p.y);
        else ctx.lineTo(p.x, p.y);
      });
      ctx.setLineDash([5, 5]);
      ctx.lineWidth = 2;
      ctx.strokeStyle = 'rgba(184, 107, 20, 0.65)';
      ctx.stroke();
      ctx.restore();
    }

    // 3. Draw all trees
    const zoom = this.cam.zoom;
    const drawTree = (t, isMatch, isSelected, isHover) => {
      const p = this.worldToScreen(this.tx(t), this.tz(t));
      if (p.x < -20 || p.x > w + 20 || p.y < -20 || p.y > h + 20) return;

      const st = SPECIES_STYLE[t.s] || SPECIES_STYLE.other;
      const baseR = Math.max(1.8, Math.min(11, (0.45 + t.h * 0.12) * Math.sqrt(zoom)));

      if (this.filterActive && !isMatch && !isSelected) {
        ctx.fillStyle = 'rgba(155, 173, 148, 0.28)';
        ctx.beginPath();
        ctx.arc(p.x, p.y, Math.max(1.4, baseR * 0.72), 0, Math.PI * 2);
        ctx.fill();
        return;
      }

      if (isSelected || isHover) {
        ctx.beginPath();
        ctx.arc(p.x, p.y, baseR + 6, 0, Math.PI * 2);
        ctx.fillStyle = isSelected ? 'rgba(36, 108, 67, 0.24)' : 'rgba(20, 59, 42, 0.16)';
        ctx.fill();
        ctx.lineWidth = 2;
        ctx.strokeStyle = '#143b2a';
        ctx.stroke();
      } else if (this.filterActive && isMatch) {
        ctx.beginPath();
        ctx.arc(p.x, p.y, baseR + 4, 0, Math.PI * 2);
        ctx.fillStyle = 'rgba(232, 165, 58, 0.34)';
        ctx.fill();
      }

      if (t.dc > 1 && zoom > 1.4) {
        ctx.beginPath();
        ctx.arc(p.x, p.y, baseR + 2.2, 0, Math.PI * 2);
        ctx.lineWidth = 1.3;
        ctx.strokeStyle = '#c87518';
        ctx.stroke();
      }

      ctx.fillStyle = st.color;
      if (st.shape === 'tri' && baseR > 2.4) {
        ctx.beginPath();
        ctx.moveTo(p.x, p.y - baseR * 1.25);
        ctx.lineTo(p.x - baseR * 1.05, p.y + baseR * 0.9);
        ctx.lineTo(p.x + baseR * 1.05, p.y + baseR * 0.9);
        ctx.closePath();
        ctx.fill();
      } else if (st.shape === 'diamond' && baseR > 2.4) {
        ctx.beginPath();
        ctx.moveTo(p.x, p.y - baseR * 1.2);
        ctx.lineTo(p.x + baseR * 1.1, p.y);
        ctx.lineTo(p.x, p.y + baseR * 1.2);
        ctx.lineTo(p.x - baseR * 1.1, p.y);
        ctx.closePath();
        ctx.fill();
      } else {
        ctx.beginPath();
        ctx.arc(p.x, p.y, baseR, 0, Math.PI * 2);
        ctx.fill();
      }

      if ((zoom > 8 && (isMatch || !this.filterActive)) || isSelected || isHover) {
        ctx.font = '600 11px -apple-system, system-ui, sans-serif';
        ctx.fillStyle = '#143b2a';
        ctx.fillText(t.n.slice(0, 28), p.x + baseR + 5, p.y + 4);
      }
    };

    const matches = [];
    for (const t of this.forest.trees) {
      const isMatch = this.hitMap.has(t.id);
      const isSelected = t.id === this.selectedId;
      const isHover = this.hoveredTree && t.id === this.hoveredTree.id;
      if (isMatch || isSelected || isHover) {
        matches.push([t, isMatch, isSelected, isHover]);
      } else {
        drawTree(t, false, false, false);
      }
    }
    for (const [t, isMatch, isSelected, isHover] of matches) {
      drawTree(t, isMatch, isSelected, isHover);
    }

    // 4. Grove labels
    ctx.textAlign = 'center';
    for (const g of groves) {
      const p = this.worldToScreen(g.x, g.z);
      const r = g.radius * this.cam.zoom;
      if (r < 14) continue;
      if (p.x < -120 || p.x > w + 120 || p.y < -60 || p.y > h + 60) continue;

      const labelY = p.y - r - 8;
      const text = `${g.label} (${g.count})`;
      ctx.font = '600 12px -apple-system, system-ui, sans-serif';
      const tw = ctx.measureText(text).width + 14;
      ctx.fillStyle = 'rgba(250, 251, 246, 0.92)';
      ctx.strokeStyle = this.layoutMode === 'semantic'
        ? 'rgba(43, 122, 120, 0.35)'
        : 'rgba(20, 59, 42, 0.16)';
      ctx.lineWidth = 1;
      roundRect(ctx, p.x - tw / 2, labelY - 14, tw, 20, 6);
      ctx.fill();
      ctx.stroke();

      ctx.fillStyle = '#143b2a';
      ctx.fillText(text, p.x, labelY);
    }
    ctx.textAlign = 'left';
  }
}

function roundRect(ctx, x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.arcTo(x + w, y, x + w, y + h, r);
  ctx.arcTo(x + w, y + h, x, y + h, r);
  ctx.arcTo(x, y + h, x, y, r);
  ctx.arcTo(x, y, x + w, y, r);
  ctx.closePath();
}

function fmtBytes(b) {
  if (!b) return '0 Б';
  const u = ['Б', 'КБ', 'МБ', 'ГБ'];
  const i = Math.min(Math.floor(Math.log(b) / Math.log(1024)), u.length - 1);
  return `${(b / 1024 ** i).toFixed(i === 0 ? 0 : 1)} ${u[i]}`;
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}
