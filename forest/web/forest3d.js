// LES v2 — Vibrant 3D Forest with fBM Terrain, Water, Procedural Botanical Trees, OrbitControls & Grove Banners

const WORLD_SCALE = 2.2;
const WATER_LEVEL = -4.2;

let _groveHills = [];
let _roads = [];

function setLandscapeLayout(groves) {
  _groveHills = groves.map((g) => ({
    x: g.x * WORLD_SCALE,
    z: g.z * WORLD_SCALE,
    r: Math.max(18, g.radius * WORLD_SCALE),
  }));
  _roads = [];
  if (_groveHills.length > 1) {
    const hub = _groveHills[0];
    // Connect hub to every grove with scenic forest roads
    for (let i = 1; i < _groveHills.length; i++) {
      _roads.push([hub, _groveHills[i]]);
    }
    // Connect adjacent outer groves in a ring proseka
    for (let i = 1; i < _groveHills.length - 1; i++) {
      const a = _groveHills[i];
      const b = _groveHills[i + 1];
      if (Math.hypot(a.x - b.x, a.z - b.z) < 280) {
        _roads.push([a, b]);
      }
    }
  }
}

function distToRoad(x, z) {
  let best = Infinity;
  for (const [a, b] of _roads) {
    const d = distToSeg(x, z, a.x, a.z, b.x, b.z);
    if (d < best) best = d;
  }
  return best;
}

function terrainY(x, z) {
  const broad = Math.sin(x * 0.0055 + 0.5) * Math.cos(z * 0.005 - 0.3) * 10.0
    + Math.sin(x * 0.0038 - z * 0.004) * 6.0;
  const med = Math.cos(x * 0.014 + 1.4) * Math.sin(z * 0.013 + 0.7) * 3.2;

  // Lift every grove onto a guaranteed dry sunlit hill/island well above WATER_LEVEL!
  let groveLift = 0;
  for (const gh of _groveHills) {
    const d = Math.hypot(x - gh.x, z - gh.z);
    const span = gh.r * 1.45;
    if (d < span) {
      const t = 1 - d / span;
      const smooth = t * t * (3 - 2 * t);
      const lift = smooth * 14.5;
      if (lift > groveLift) groveLift = lift;
    }
  }

  // Keep roads dry (slight causeway lift so roads cross valleys cleanly)
  const rDist = distToRoad(x, z);
  let roadLift = 0;
  if (rDist < 16) {
    const rt = 1 - rDist / 16;
    roadLift = rt * rt * 7.5;
  }

  let y = broad + med + Math.max(groveLift, roadLift);
  // Hard guarantee: inside any grove footprint, terrain is ALWAYS dry land (never underwater)
  if (groveLift > 1.2 && y < WATER_LEVEL + 2.8) {
    y = WATER_LEVEL + 2.8 + groveLift * 0.25;
  }
  if (rDist < 9 && y < WATER_LEVEL + 1.6) {
    y = WATER_LEVEL + 1.6;
  }
  return y;
}

function fileSizeToScale(bytes) {
  if (!bytes || bytes <= 512) return 0.52;
  const log2kb = Math.max(0, Math.log2(bytes / 1024));
  return Math.max(0.52, Math.min(2.75, 0.55 + log2kb * 0.11));
}

function distToSeg(px, pz, ax, az, bx, bz) {
  const dx = bx - ax, dz = bz - az;
  const len2 = dx * dx + dz * dz;
  if (len2 < 1e-4) return Math.hypot(px - ax, pz - az);
  const t = Math.max(0, Math.min(1, ((px - ax) * dx + (pz - az) * dz) / len2));
  return Math.hypot(px - (ax + dx * t), pz - (az + dz * t));
}

// Helper to merge multiple BufferGeometries with per-part vertex colors into 1 crisp stylized mesh
function buildMergedGeometry(THREE, parts) {
  let totalVerts = 0;
  const prepared = [];
  for (const { geo, colBottom, colTop, pos, scale } of parts) {
    const g = geo.index ? geo.toNonIndexed() : geo.clone();
    if (scale) g.scale(scale[0], scale[1], scale[2]);
    if (pos) g.translate(pos[0], pos[1], pos[2]);
    g.computeVertexNormals();
    const pAttr = g.attributes.position;
    let minY = Infinity, maxY = -Infinity;
    for (let i = 0; i < pAttr.count; i++) {
      const y = pAttr.getY(i);
      if (y < minY) minY = y;
      if (y > maxY) maxY = y;
    }
    const span = Math.max(0.01, maxY - minY);
    const cols = new Float32Array(pAttr.count * 3);
    const c1 = new THREE.Color(colBottom);
    const c2 = new THREE.Color(colTop);
    const tmp = new THREE.Color();
    for (let i = 0; i < pAttr.count; i++) {
      const t = (pAttr.getY(i) - minY) / span;
      tmp.copy(c1).lerp(c2, t);
      cols[i * 3] = tmp.r;
      cols[i * 3 + 1] = tmp.g;
      cols[i * 3 + 2] = tmp.b;
    }
    totalVerts += pAttr.count;
    prepared.push({ pAttr, nAttr: g.attributes.normal, cols });
    g.dispose();
  }

  const positions = new Float32Array(totalVerts * 3);
  const normals = new Float32Array(totalVerts * 3);
  const colors = new Float32Array(totalVerts * 3);
  let offset = 0;
  for (const { pAttr, nAttr, cols } of prepared) {
    positions.set(pAttr.array, offset * 3);
    normals.set(nAttr.array, offset * 3);
    colors.set(cols, offset * 3);
    offset += pAttr.count;
  }

  const out = new THREE.BufferGeometry();
  out.setAttribute('position', new THREE.BufferAttribute(positions, 3));
  out.setAttribute('normal', new THREE.BufferAttribute(normals, 3));
  out.setAttribute('color', new THREE.BufferAttribute(colors, 3));
  return out;
}

function createBotanicalTreeGeometry(THREE, species) {
  const trunk = new THREE.CylinderGeometry(0.14, 0.34, 1.0, 6);
  const cone = new THREE.ConeGeometry(1.0, 1.0, 7);
  const puff = new THREE.IcosahedronGeometry(1.0, 1);

  let parts = [];
  switch (species) {
    case 'pdf': // Multi-tiered lush Spruce (Ель)
      parts = [
        { geo: trunk, colBottom: 0x3b2a1c, colTop: 0x5c412d, pos: [0, 0.9, 0], scale: [1.0, 1.8, 1.0] },
        { geo: cone, colBottom: 0x0e4422, colTop: 0x1d753b, pos: [0, 2.2, 0], scale: [1.85, 1.8, 1.85] },
        { geo: cone, colBottom: 0x125229, colTop: 0x248c46, pos: [0, 3.3, 0], scale: [1.48, 1.6, 1.48] },
        { geo: cone, colBottom: 0x186634, colTop: 0x2fa656, pos: [0, 4.3, 0], scale: [1.05, 1.5, 1.05] },
        { geo: cone, colBottom: 0x217a3e, colTop: 0x42bf68, pos: [0, 5.2, 0], scale: [0.62, 1.2, 0.62] },
      ];
      break;
    case 'cad': // Tall Engineering Larch (Лиственница CAD/BIM)
      parts = [
        { geo: trunk, colBottom: 0x4c3422, colTop: 0x6c4c33, pos: [0, 1.4, 0], scale: [0.95, 2.8, 0.95] },
        { geo: cone, colBottom: 0x144b5e, colTop: 0x29879e, pos: [0, 3.0, 0], scale: [1.65, 1.6, 1.65] },
        { geo: cone, colBottom: 0x1a5e75, colTop: 0x34a2bd, pos: [0, 4.2, 0], scale: [1.25, 1.5, 1.25] },
        { geo: cone, colBottom: 0x24758f, colTop: 0x4cc2db, pos: [0, 5.3, 0], scale: [0.78, 1.3, 0.78] },
      ];
      break;
    case 'text': // Broad Clustered Oak (Дуб)
      parts = [
        { geo: trunk, colBottom: 0x3e2c1e, colTop: 0x5c4430, pos: [0, 1.3, 0], scale: [1.25, 2.6, 1.25] },
        { geo: puff, colBottom: 0x1a5724, colTop: 0x47a33d, pos: [0, 3.6, 0], scale: [1.6, 1.2, 1.6] },
        { geo: puff, colBottom: 0x1f642a, colTop: 0x55b846, pos: [1.05, 3.0, 0.55], scale: [1.05, 0.85, 1.05] },
        { geo: puff, colBottom: 0x174f20, colTop: 0x429938, pos: [-1.0, 3.1, -0.45], scale: [1.1, 0.85, 1.1] },
        { geo: puff, colBottom: 0x20682c, colTop: 0x5ec44d, pos: [0.1, 3.2, -1.0], scale: [0.95, 0.8, 0.95] },
      ];
      break;
    case 'table': // White-Barked Birch (Берёза)
      parts = [
        { geo: trunk, colBottom: 0x5a5e56, colTop: 0xf0f4ec, pos: [0, 1.7, 0], scale: [0.75, 3.4, 0.75] },
        { geo: puff, colBottom: 0x3d7d28, colTop: 0x8ed448, pos: [0, 4.2, 0], scale: [1.2, 1.4, 1.2] },
        { geo: puff, colBottom: 0x468f2e, colTop: 0x9ce354, pos: [0.7, 3.4, 0.35], scale: [0.85, 0.95, 0.85] },
        { geo: puff, colBottom: 0x397525, colTop: 0x85cc43, pos: [-0.65, 3.6, -0.4], scale: [0.82, 0.9, 0.82] },
      ];
      break;
    case 'slides': // Fiery Amber Maple (Клён)
      parts = [
        { geo: trunk, colBottom: 0x473324, colTop: 0x664a34, pos: [0, 1.25, 0], scale: [1.05, 2.5, 1.05] },
        { geo: puff, colBottom: 0xa63c12, colTop: 0xf79b28, pos: [0, 3.5, 0], scale: [1.55, 1.15, 1.55] },
        { geo: puff, colBottom: 0xb84616, colTop: 0xffad33, pos: [0.95, 2.9, -0.4], scale: [1.0, 0.8, 1.0] },
        { geo: puff, colBottom: 0x94330e, colTop: 0xeb8a1e, pos: [-0.9, 3.0, 0.5], scale: [0.98, 0.8, 0.98] },
      ];
      break;
    case 'image': // Tall Mediterranean Cypress (Кипарис)
      parts = [
        { geo: trunk, colBottom: 0x422d1e, colTop: 0x593d29, pos: [0, 0.7, 0], scale: [0.7, 1.4, 0.7] },
        { geo: puff, colBottom: 0x104d4a, colTop: 0x28998e, pos: [0, 2.2, 0], scale: [0.88, 1.2, 0.88] },
        { geo: puff, colBottom: 0x145e5a, colTop: 0x30b0a3, pos: [0, 3.6, 0], scale: [0.7, 1.15, 0.7] },
        { geo: puff, colBottom: 0x1a706b, colTop: 0x3dc7b9, pos: [0, 4.9, 0], scale: [0.46, 0.95, 0.46] },
      ];
      break;
    case 'code': // Tall Scots Pine (Сосна)
      parts = [
        { geo: trunk, colBottom: 0x5c341f, colTop: 0x9c5a34, pos: [0, 2.0, 0], scale: [0.9, 4.0, 0.9] },
        { geo: puff, colBottom: 0x1c4a46, colTop: 0x3b857a, pos: [0, 4.5, 0], scale: [1.7, 0.72, 1.7] },
        { geo: puff, colBottom: 0x225752, colTop: 0x48998c, pos: [0.9, 4.1, 0.4], scale: [1.05, 0.55, 1.05] },
      ];
      break;
    case 'archive': // Rooted Wooden Stump + Sprout (Пень)
      parts = [
        { geo: new THREE.CylinderGeometry(0.62, 0.86, 1.25, 8), colBottom: 0x4a3522, colTop: 0x8c6d4a, pos: [0, 0.62, 0], scale: [1, 1, 1] },
        { geo: puff, colBottom: 0x245e24, colTop: 0x62bd44, pos: [0.6, 0.75, 0.25], scale: [0.45, 0.42, 0.45] },
      ];
      break;
    default: // Aspen / Juniper
      parts = [
        { geo: trunk, colBottom: 0x4d433c, colTop: 0x6e6259, pos: [0, 1.3, 0], scale: [0.85, 2.6, 0.85] },
        { geo: puff, colBottom: 0x5c2e61, colTop: 0xa65ca3, pos: [0, 3.5, 0], scale: [1.3, 1.25, 1.3] },
        { geo: puff, colBottom: 0x4d2552, colTop: 0x944d91, pos: [-0.7, 2.9, 0.4], scale: [0.85, 0.8, 0.85] },
      ];
      break;
  }

  trunk.dispose();
  cone.dispose();
  puff.dispose();
  return buildMergedGeometry(THREE, parts);
}

export class FirstPersonForest {
  constructor(container, hudLocation, hudHover, minimapCanvas, callbacks) {
    this.container = container;
    this.hudLocation = hudLocation;
    this.hudHover = hudHover;
    this.minimap = minimapCanvas;
    this.minimapCtx = minimapCanvas ? minimapCanvas.getContext('2d') : null;
    this.cb = callbacks;

    this.THREE = null;
    this.OrbitControls = null;
    this.ready = false;
    this.active = false;
    this.forest = { groves: [], semantic_groves: [], trees: [], extent: 120, semantic_extent: 120 };
    this.layoutMode = 'folders';
    this.atmoIndex = 0; // 0 = Morning, 1 = Golden Hour, 2 = Twilight

    this.hitList = [];
    this.hitSet = new Set();
    this.filterActive = false;
    this.selectedId = null;

    this.keys = new Set();
    this.highAltitude = true;
    this.tourIndex = -1;
    this.tourAuto = false;
    this.tourTimer = 0;
    this.flyTarget = null;

    this.treeIdToTree = new Map();
    this.speciesMeshes = [];
    this.treeGroup = null;
    this.terrainGroup = null;
    this.bannerGroup = null;
    this.beaconGroup = null;
    this.dragStart = null;
  }

  tx(t) { return (this.layoutMode === 'semantic' ? t.sx : t.x) * WORLD_SCALE; }
  tz(t) { return (this.layoutMode === 'semantic' ? t.scz : t.z) * WORLD_SCALE; }
  activeGroves() {
    if (this.layoutMode === 'semantic' && this.forest.semantic_groves?.length) {
      return this.forest.semantic_groves;
    }
    return this.forest.groves || [];
  }
  activeExtent() {
    const raw = this.layoutMode === 'semantic'
      ? (this.forest.semantic_extent || this.forest.extent || 120)
      : (this.forest.extent || 120);
    return raw * WORLD_SCALE;
  }

  async init() {
    if (this.ready) return;
    try {
      const [threeMod, orbitMod] = await Promise.all([
        import('https://esm.sh/three@0.170.0'),
        import('https://esm.sh/three@0.170.0/examples/jsm/controls/OrbitControls.js'),
      ]);
      this.THREE = threeMod;
      this.OrbitControls = orbitMod.OrbitControls;
    } catch (err) {
      this.container.innerHTML = `<div style="padding:48px;text-align:center;color:#143b2a">
        <h3>Не удалось загрузить 3D-движок</h3><p>${err.message}</p></div>`;
      return;
    }

    const THREE = this.THREE;
    this.scene = new THREE.Scene();

    const w = this.container.clientWidth || 960;
    const h = this.container.clientHeight || 620;
    this.camera = new THREE.PerspectiveCamera(54, w / h, 0.5, 4200);
    this.camera.position.set(0, 210, 340);

    this.renderer = new THREE.WebGLRenderer({ antialias: true, powerPreference: 'high-performance' });
    this.renderer.setPixelRatio(Math.min(window.devicePixelRatio || 1, 2));
    this.renderer.setSize(w, h);
    this.renderer.toneMapping = THREE.ACESFilmicToneMapping;
    this.renderer.toneMappingExposure = 1.08;
    this.container.innerHTML = '';
    this.container.appendChild(this.renderer.domElement);

    // Silky OrbitControls: Left-drag = orbit, Right-drag = pan, Wheel = zoom!
    this.controls = new this.OrbitControls(this.camera, this.renderer.domElement);
    this.controls.enableDamping = true;
    this.controls.dampingFactor = 0.07;
    this.controls.maxPolarAngle = Math.PI * 0.485;
    this.controls.minDistance = 8;
    this.controls.maxDistance = 1400;
    this.controls.target.set(0, 6, 0);

    this.hemiLight = new THREE.HemisphereLight(0xdff0ff, 0x5c7a48, 1.15);
    this.scene.add(this.hemiLight);

    this.sunLight = new THREE.DirectionalLight(0xfff4d6, 1.65);
    this.sunLight.position.set(180, 260, 140);
    this.scene.add(this.sunLight);

    this.terrainGroup = new THREE.Group();
    this.treeGroup = new THREE.Group();
    this.bannerGroup = new THREE.Group();
    this.beaconGroup = new THREE.Group();
    this.scene.add(this.terrainGroup, this.treeGroup, this.bannerGroup, this.beaconGroup);

    this._applyAtmosphere();

    this.raycaster = new THREE.Raycaster();
    this.mouseNDC = new THREE.Vector2();
    this.clock = new THREE.Clock();

    this._bindControls();
    this.ready = true;

    if (this.forest.trees.length) {
      this._buildWorld();
      this._rebuildBeacons();
    }
    this._animate();
  }

  setActive(flag) {
    this.active = flag;
    if (flag) {
      this.init().then(() => this.resize());
    }
  }

  resize() {
    if (!this.ready) return;
    const w = this.container.clientWidth;
    const h = this.container.clientHeight;
    if (!w || !h) return;
    this.camera.aspect = w / h;
    this.camera.updateProjectionMatrix();
    this.renderer.setSize(w, h);
  }

  setForest(forest) {
    this.forest = forest;
    this.treeIdToTree.clear();
    for (const t of forest.trees) {
      this.treeIdToTree.set(t.id, t);
    }
    if (this.ready) {
      this._buildWorld();
      this._rebuildBeacons();
    }
  }

  setLayoutMode(mode) {
    if (this.layoutMode === mode) return;
    this.layoutMode = mode;
    if (this.ready && this.forest.trees.length) {
      this._buildWorld();
      this._rebuildBeacons();
    }
  }

  toggleAtmosphere() {
    this.atmoIndex = (this.atmoIndex + 1) % 3;
    if (this.ready) {
      this._applyAtmosphere();
      this._rebuildBeacons();
    }
    return this.atmoIndex === 2;
  }

  _applyAtmosphere() {
    const THREE = this.THREE;
    if (this.atmoIndex === 0) {
      // Bright Clear Summer Morning
      this.scene.background = new THREE.Color(0x88c4f2);
      this.scene.fog = new THREE.FogExp2(0xb8dcf5, 0.00055);
      this.hemiLight.color.setHex(0xe8f5ff);
      this.hemiLight.groundColor.setHex(0x527a3d);
      this.hemiLight.intensity = 1.25;
      this.sunLight.color.setHex(0xfff5dc);
      this.sunLight.intensity = 1.75;
      this.sunLight.position.set(180, 260, 140);
    } else if (this.atmoIndex === 1) {
      // Firewatch Golden Hour
      this.scene.background = new THREE.Color(0xf0be8c);
      this.scene.fog = new THREE.FogExp2(0xf2c99e, 0.00068);
      this.hemiLight.color.setHex(0xffd9a8);
      this.hemiLight.groundColor.setHex(0x6b4f34);
      this.hemiLight.intensity = 1.05;
      this.sunLight.color.setHex(0xffaa4c);
      this.sunLight.intensity = 1.85;
      this.sunLight.position.set(280, 95, 160);
    } else {
      // Pine Twilight with Glowing Fireflies
      this.scene.background = new THREE.Color(0x0f211a);
      this.scene.fog = new THREE.FogExp2(0x132920, 0.00095);
      this.hemiLight.color.setHex(0x4c826e);
      this.hemiLight.groundColor.setHex(0x13241b);
      this.hemiLight.intensity = 0.85;
      this.sunLight.color.setHex(0x9bcaff);
      this.sunLight.intensity = 0.85;
      this.sunLight.position.set(-160, 200, -120);
    }
  }

  setSearchHits(hits, isFiltered) {
    this.hitList = hits || [];
    this.filterActive = isFiltered;
    this.hitSet = new Set(this.hitList.map((h) => h.id));
    this.tourIndex = -1;
    if (this.ready) {
      this._updateTreeTint();
      this._rebuildBeacons();
    }
  }

  setSelected(id) {
    this.selectedId = id;
    if (this.ready) this._rebuildBeacons();
  }

  flyToOverview() {
    const ext = Math.max(200, this.activeExtent());
    this.flyTarget = {
      pos: new this.THREE.Vector3(0, ext * 0.62, ext * 1.08),
      target: new this.THREE.Vector3(0, 6, 0),
    };
    this.highAltitude = true;
  }

  flyToTree(tree) {
    if (!tree || !this.THREE) return;
    this.tourAuto = false;
    const tx = this.tx(tree);
    const tz = this.tz(tree);
    const ty = terrainY(tx, tz);
    const th = fileSizeToScale(tree.sz) * 5.2;
    const dist = Math.max(14, th * 1.8 + 10);
    const ang = Math.atan2(this.camera.position.z - tz, this.camera.position.x - tx);
    this.flyTarget = {
      pos: new this.THREE.Vector3(tx + Math.cos(ang) * dist, ty + Math.max(8, th * 0.85), tz + Math.sin(ang) * dist),
      target: new this.THREE.Vector3(tx, ty + th * 0.45, tz),
    };
  }

  toggleAltitude() {
    this.highAltitude = !this.highAltitude;
    if (this.ready) {
      if (this.highAltitude) {
        this.flyToOverview();
      } else {
        const tgt = this.controls.target.clone();
        const gy = terrainY(tgt.x, tgt.z);
        this.flyTarget = {
          pos: new this.THREE.Vector3(tgt.x, gy + 12, tgt.z + 28),
          target: new this.THREE.Vector3(tgt.x, gy + 4, tgt.z),
        };
      }
    }
    return this.highAltitude;
  }

  stepHit(delta) {
    if (!this.hitList.length) return;
    this.tourAuto = false;
    this.tourIndex = (this.tourIndex + delta + this.hitList.length) % this.hitList.length;
    const hit = this.hitList[this.tourIndex];
    const tree = this.treeIdToTree.get(hit.id);
    if (tree) {
      this.flyToTree(tree);
      if (this.cb.onSelect) this.cb.onSelect(tree.id);
    }
  }

  toggleTour() {
    if (!this.hitList.length) return false;
    this.tourAuto = !this.tourAuto;
    if (this.tourAuto) {
      this.tourTimer = 0;
      this.stepHit(1);
      this.tourAuto = true;
    }
    return this.tourAuto;
  }

  _clearGroup(group) {
    while (group.children.length) {
      const c = group.children[0];
      group.remove(c);
      if (c.geometry) c.geometry.dispose();
      if (c.material) {
        if (c.material.map) c.material.map.dispose();
        c.material.dispose();
      }
    }
  }

  _buildTerrain(groves) {
    const THREE = this.THREE;
    this._clearGroup(this.terrainGroup);
    setLandscapeLayout(groves);

    const ext = Math.max(240, this.activeExtent());
    const size = ext * 2.8;
    const segs = 120;
    const geo = new THREE.PlaneGeometry(size, size, segs, segs);
    geo.rotateX(-Math.PI / 2);

    const pos = geo.attributes.position;
    const colors = new Float32Array(pos.count * 3);

    for (let i = 0; i < pos.count; i++) {
      const x = pos.getX(i);
      const z = pos.getZ(i);
      const y = terrainY(x, z);
      pos.setY(i, y);

      const rDist = distToRoad(x, z);
      let inGrove = false;
      for (const gc of _groveHills) {
        if (Math.hypot(x - gc.x, z - gc.z) < gc.r * 0.94) {
          inGrove = true;
          break;
        }
      }

      let r, g, b;
      if (y < WATER_LEVEL + 1.1) {
        // Golden sandy shoreline
        r = 0.82; g = 0.75; b = 0.52;
      } else if (rDist < 5.8) {
        // Crisp warm sandy-gravel forest road separating groves
        const edge = Math.max(0, Math.min(1, (rDist - 3.2) / 2.6));
        r = 0.78 - edge * 0.34;
        g = 0.68 - edge * 0.12;
        b = 0.48 - edge * 0.24;
      } else if (rDist < 9.5) {
        // Lush bright sunlit proseka grass shoulder along roads
        r = 0.42; g = 0.74; b = 0.28;
      } else if (inGrove) {
        // Rich mossy pine forest floor on grove hills
        const t = Math.max(0, Math.min(1, (y + 2) / 22));
        r = 0.22 + t * 0.12; g = 0.50 + t * 0.14; b = 0.17 + t * 0.06;
      } else {
        // Vivid sunlit emerald meadow valleys
        const t = Math.max(0, Math.min(1, (y + 4) / 24));
        r = 0.30 + t * 0.22; g = 0.65 + t * 0.15; b = 0.19 + t * 0.08;
      }
      colors[i * 3] = r;
      colors[i * 3 + 1] = g;
      colors[i * 3 + 2] = b;
    }

    geo.setAttribute('color', new THREE.BufferAttribute(colors, 3));
    geo.computeVertexNormals();

    const terrainMat = new THREE.MeshLambertMaterial({ vertexColors: true });
    this.terrainGroup.add(new THREE.Mesh(geo, terrainMat));

    // Animated rippling forest water (gentle waves + sky specular shimmer)
    const waterGeo = new THREE.PlaneGeometry(size, size, 44, 44);
    waterGeo.rotateX(-Math.PI / 2);
    this._waterBaseY = new Float32Array(waterGeo.attributes.position.count);
    const waterMat = new THREE.MeshPhongMaterial({
      color: 0x1b7fa8,
      emissive: 0x062536,
      specular: 0xe6f7ff,
      shininess: 110,
      transparent: true,
      opacity: 0.78,
      flatShading: true,
    });
    this.waterMesh = new THREE.Mesh(waterGeo, waterMat);
    this.waterMesh.position.y = WATER_LEVEL;
    this.terrainGroup.add(this.waterMesh);

    // 10,000 3D Grass Tufts (InstancedMesh) scattered across dry hills & clearings!
    const blade1 = new THREE.ConeGeometry(0.22, 1.35, 3);
    blade1.translate(0, 0.65, 0);
    const grassGeo = buildMergedGeometry(THREE, [
      { geo: blade1, colBottom: 0x1f5c22, colTop: 0x76cc44, pos: [0, 0, 0], scale: [1.0, 1.0, 1.0] },
      { geo: blade1, colBottom: 0x1c521f, colTop: 0x68bf3b, pos: [0.35, -0.05, 0.2], scale: [0.85, 0.85, 0.85] },
      { geo: blade1, colBottom: 0x246627, colTop: 0x82d94e, pos: [-0.32, -0.05, -0.18], scale: [0.9, 0.9, 0.9] },
    ]);
    blade1.dispose();
    const grassMat = new THREE.MeshLambertMaterial({ vertexColors: true });
    const grassCount = 9000;
    const grassMesh = new THREE.InstancedMesh(grassGeo, grassMat, grassCount);
    const dummy = new THREE.Object3D();
    let placed = 0;
    for (let i = 0; i < grassCount * 2 && placed < grassCount; i++) {
      const ang = i * 2.3999632;
      const rad = Math.sqrt((i + 0.5) / (grassCount * 2)) * ext * 1.15;
      const gx = Math.cos(ang) * rad;
      const gz = Math.sin(ang) * rad;
      if (distToRoad(gx, gz) < 5.6) continue;
      const gy = terrainY(gx, gz);
      if (gy < WATER_LEVEL + 1.3) continue;
      dummy.position.set(gx, gy - 0.1, gz);
      dummy.rotation.set(0, (i * 1.73) % (Math.PI * 2), 0);
      const sc = 0.75 + ((i * 37) % 100) / 110;
      dummy.scale.set(sc, sc * (0.85 + ((i * 13) % 40) / 100), sc);
      dummy.updateMatrix();
      grassMesh.setMatrixAt(placed++, dummy.matrix);
    }
    grassMesh.count = placed;
    grassMesh.instanceMatrix.needsUpdate = true;
    this.terrainGroup.add(grassMesh);
  }

  _makeGroveBanner(text, count) {
    const THREE = this.THREE;
    const canvas = document.createElement('canvas');
    canvas.width = 640;
    canvas.height = 112;
    const ctx = canvas.getContext('2d');

    ctx.fillStyle = 'rgba(18, 56, 38, 0.90)';
    ctx.strokeStyle = 'rgba(244, 212, 128, 0.85)';
    ctx.lineWidth = 4;
    ctx.beginPath();
    ctx.roundRect(10, 14, 620, 84, 22);
    ctx.fill();
    ctx.stroke();

    ctx.font = '700 32px -apple-system, system-ui, sans-serif';
    ctx.fillStyle = '#fafbf6';
    ctx.textAlign = 'center';
    ctx.textBaseline = 'middle';
    const label = `${text.length > 26 ? text.slice(0, 25) + '…' : text} (${count})`;
    ctx.fillText(label, 320, 56);

    const tex = new THREE.CanvasTexture(canvas);
    const mat = new THREE.SpriteMaterial({ map: tex, transparent: true, depthTest: false });
    const sp = new THREE.Sprite(mat);
    sp.scale.set(34, 6, 1);
    return sp;
  }

  _buildWorld() {
    const THREE = this.THREE;
    const groves = this.activeGroves();
    this._buildTerrain(groves);

    this._clearGroup(this.treeGroup);
    this._clearGroup(this.bannerGroup);
    this.speciesMeshes = [];

    // Floating 3D banners above every grove so it's 100% clear what each grove means!
    for (const g of groves) {
      const gx = g.x * WORLD_SCALE;
      const gz = g.z * WORLD_SCALE;
      const gy = terrainY(gx, gz) + 22;
      const sp = this._makeGroveBanner(g.label, g.count);
      sp.position.set(gx, gy, gz);
      this.bannerGroup.add(sp);
    }

    const trees = this.forest.trees;
    if (!trees.length) return;

    const bySpecies = new Map();
    for (const t of trees) {
      const sp = t.s || 'other';
      if (!bySpecies.has(sp)) bySpecies.set(sp, []);
      bySpecies.get(sp).push(t);
    }

    const dummy = new THREE.Object3D();
    for (const [sp, list] of bySpecies.entries()) {
      const geo = createBotanicalTreeGeometry(THREE, sp);
      const mat = new THREE.MeshLambertMaterial({ vertexColors: true });
      const mesh = new THREE.InstancedMesh(geo, mat, list.length);

      for (let i = 0; i < list.length; i++) {
        const t = list[i];
        let x = this.tx(t);
        let z = this.tz(t);
        // Keep roads & prosekas completely clear of trees!
        if (distToRoad(x, z) < 7.2) {
          const pushAng = ((t.id % 2 === 0 ? 1 : -1) * 1.1) + (t.id * 0.37);
          x += Math.cos(pushAng) * 8.0;
          z += Math.sin(pushAng) * 8.0;
        }
        let y = terrainY(x, z);
        // Hard water check: never allow any tree to stand underwater
        if (y < WATER_LEVEL + 1.4) {
          y = WATER_LEVEL + 1.4;
        }
        const sc = fileSizeToScale(t.sz);
        const verBoost = (t.vc || 1) > 1 ? 1.14 : 1.0;
        dummy.position.set(x, y - 0.15, z);
        dummy.rotation.set(
          t.dc > 1 ? 0.08 : 0, // Subtle tilt for duplicate trees
          (t.id * 2.399963) % (Math.PI * 2),
          0
        );
        dummy.scale.set(sc * verBoost, sc * verBoost, sc * verBoost);
        dummy.updateMatrix();
        mesh.setMatrixAt(i, dummy.matrix);
      }
      mesh.instanceMatrix.needsUpdate = true;
      this.treeGroup.add(mesh);
      this.speciesMeshes.push({ species: sp, mesh, trees: list });
    }

    this._updateTreeTint();
    this.flyToOverview();
  }

  _updateTreeTint() {
    if (!this.THREE) return;
    const THREE = this.THREE;
    const white = new THREE.Color(0xffffff);
    const ghost = new THREE.Color(0x526356);
    const autumn = new THREE.Color(0xebaa52);
    const dup = new THREE.Color(0xf0b848);
    const glow = new THREE.Color(0xffe999);
    const col = new THREE.Color();
    const dummy = new THREE.Object3D();

    for (const { mesh, trees } of this.speciesMeshes) {
      for (let i = 0; i < trees.length; i++) {
        const t = trees[i];
        const isHit = this.hitSet.has(t.id) || t.id === this.selectedId;

        // Recompute transform so filtered-out trees shrink cleanly out of the way and matching trees stand tall!
        let x = this.tx(t);
        let z = this.tz(t);
        if (distToRoad(x, z) < 7.2) {
          const pushAng = ((t.id % 2 === 0 ? 1 : -1) * 1.1) + (t.id * 0.37);
          x += Math.cos(pushAng) * 8.0;
          z += Math.sin(pushAng) * 8.0;
        }
        let y = terrainY(x, z);
        if (y < WATER_LEVEL + 1.4) y = WATER_LEVEL + 1.4;
        const baseSc = fileSizeToScale(t.sz) * ((t.vc || 1) > 1 ? 1.14 : 1.0);
        const sc = this.filterActive ? (isHit ? baseSc * 1.28 : baseSc * 0.14) : baseSc;

        dummy.position.set(x, y - 0.15, z);
        dummy.rotation.set(t.dc > 1 ? 0.08 : 0, (t.id * 2.399963) % (Math.PI * 2), 0);
        dummy.scale.set(sc, sc, sc);
        dummy.updateMatrix();
        mesh.setMatrixAt(i, dummy.matrix);

        if (this.filterActive && !isHit) {
          col.copy(ghost);
        } else if (this.filterActive && isHit) {
          col.copy(glow);
        } else if (t.dc > 1) {
          col.copy(white).lerp(dup, 0.35);
        } else if ((t.f ?? 0.5) < 0.28) {
          col.copy(white).lerp(autumn, 0.32);
        } else {
          col.copy(white);
        }
        mesh.setColorAt(i, col);
      }
      mesh.instanceMatrix.needsUpdate = true;
      if (mesh.instanceColor) mesh.instanceColor.needsUpdate = true;
    }
  }

  _rebuildBeacons() {
    if (!this.beaconGroup || !this.THREE) return;
    const THREE = this.THREE;
    this._clearGroup(this.beaconGroup);

    const targets = this.filterActive ? this.hitList.slice(0, 20) : [];
    const beamGeo = new THREE.CylinderGeometry(0.35, 0.85, 68, 8, 1, true);
    beamGeo.translate(0, 34, 0);

    const trailPoints = [];
    for (const h of targets) {
      const hx = (this.layoutMode === 'semantic' ? h.sx : h.x) * WORLD_SCALE;
      const hz = (this.layoutMode === 'semantic' ? h.scz : h.z) * WORLD_SCALE;
      const hy = terrainY(hx, hz);
      const isSel = h.id === this.selectedId;
      const mat = new THREE.MeshBasicMaterial({
        color: isSel ? 0x2fd178 : 0xffbe3b,
        transparent: true,
        opacity: isSel ? 0.52 : 0.30,
        side: THREE.DoubleSide,
        depthWrite: false,
      });
      const beam = new THREE.Mesh(beamGeo, mat);
      beam.position.set(hx, hy, hz);
      this.beaconGroup.add(beam);
      trailPoints.push(new THREE.Vector3(hx, hy + 2.0, hz));
    }

    if (trailPoints.length > 1) {
      const lineGeo = new THREE.BufferGeometry().setFromPoints(trailPoints);
      const lineMat = new THREE.LineBasicMaterial({ color: 0xffb830 });
      this.beaconGroup.add(new THREE.Line(lineGeo, lineMat));
    }
  }

  _renderMinimap() {
    const ctx = this.minimapCtx;
    if (!ctx || !this.camera) return;
    const size = this.minimap.width;
    const ext = Math.max(160, this.activeExtent());
    const scale = (size * 0.44) / ext;
    const toX = (wx) => size / 2 + wx * scale;
    const toY = (wz) => size / 2 + wz * scale;

    ctx.clearRect(0, 0, size, size);
    for (const g of this.activeGroves()) {
      ctx.beginPath();
      ctx.arc(toX(g.x * WORLD_SCALE), toY(g.z * WORLD_SCALE), Math.max(2.5, g.radius * WORLD_SCALE * scale), 0, Math.PI * 2);
      ctx.fillStyle = 'rgba(36, 108, 67, 0.18)';
      ctx.fill();
      ctx.strokeStyle = 'rgba(36, 108, 67, 0.45)';
      ctx.lineWidth = 1;
      ctx.stroke();
    }
    if (this.filterActive) {
      ctx.fillStyle = '#e59a24';
      for (const h of this.hitList.slice(0, 60)) {
        const hx = (this.layoutMode === 'semantic' ? h.sx : h.x) * WORLD_SCALE;
        const hz = (this.layoutMode === 'semantic' ? h.scz : h.z) * WORLD_SCALE;
        ctx.beginPath();
        ctx.arc(toX(hx), toY(hz), 2.3, 0, Math.PI * 2);
        ctx.fill();
      }
    }
    const px = toX(this.camera.position.x);
    const py = toY(this.camera.position.z);
    ctx.beginPath();
    ctx.arc(px, py, 4.2, 0, Math.PI * 2);
    ctx.fillStyle = '#143b2a';
    ctx.fill();
  }

  _raycastMouse(e) {
    if (!this.speciesMeshes.length) return null;
    const rect = this.renderer.domElement.getBoundingClientRect();
    this.mouseNDC.x = ((e.clientX - rect.left) / rect.width) * 2 - 1;
    this.mouseNDC.y = -((e.clientY - rect.top) / rect.height) * 2 + 1;
    this.raycaster.setFromCamera(this.mouseNDC, this.camera);
    let bestHit = null, bestTree = null;
    for (const { mesh, trees } of this.speciesMeshes) {
      const hits = this.raycaster.intersectObject(mesh, false);
      if (hits.length > 0 && hits[0].instanceId != null) {
        if (!bestHit || hits[0].distance < bestHit.distance) {
          bestHit = hits[0];
          bestTree = trees[hits[0].instanceId];
        }
      }
    }
    return bestTree;
  }

  _bindControls() {
    const dom = this.renderer.domElement;
    dom.addEventListener('pointerdown', (e) => {
      this.flyTarget = null;
      this.tourAuto = false;
      this.dragStart = { x: e.clientX, y: e.clientY };
    });
    dom.addEventListener('pointerup', (e) => {
      if (!this.dragStart) return;
      const moved = Math.hypot(e.clientX - this.dragStart.x, e.clientY - this.dragStart.y);
      this.dragStart = null;
      if (moved < 5) {
        const tree = this._raycastMouse(e);
        if (tree && this.cb.onSelect) this.cb.onSelect(tree.id);
      }
    });
    dom.addEventListener('dblclick', (e) => {
      const tree = this._raycastMouse(e);
      if (tree) {
        this.flyToTree(tree);
        if (this.cb.onSelect) this.cb.onSelect(tree.id);
      }
    });
    window.addEventListener('keydown', (e) => {
      if (!this.active) return;
      if (document.activeElement && ['INPUT', 'TEXTAREA', 'SELECT'].includes(document.activeElement.tagName)) return;
      this.keys.add(e.code);
      if (e.code === 'Digit0' || e.code === 'KeyV') this.flyToOverview();
    });
    window.addEventListener('keyup', (e) => this.keys.delete(e.code));
  }

  _animate() {
    requestAnimationFrame(() => this._animate());
    if (!this.active || !this.ready) return;

    const dt = Math.min(0.05, this.clock.getDelta());

    if (this.tourAuto && this.hitList.length) {
      this.tourTimer += dt;
      if (this.tourTimer > 3.8) {
        this.tourTimer = 0;
        this.tourIndex = (this.tourIndex + 1) % this.hitList.length;
        const hit = this.hitList[this.tourIndex];
        const tree = this.treeIdToTree.get(hit.id);
        if (tree) {
          this.flyToTree(tree);
          this.tourAuto = true;
          if (this.cb.onSelect) this.cb.onSelect(tree.id);
        }
      }
    }

    if (this.flyTarget) {
      const t = 1 - Math.exp(-4.5 * dt);
      this.camera.position.lerp(this.flyTarget.pos, t);
      this.controls.target.lerp(this.flyTarget.target, t);
      if (this.camera.position.distanceTo(this.flyTarget.pos) < 0.4) {
        this.flyTarget = null;
      }
    } else if (this.keys.size) {
      const speed = (this.keys.has('ShiftLeft') || this.keys.has('ShiftRight') ? 130 : 55) * dt;
      const fwd = new this.THREE.Vector3();
      this.camera.getWorldDirection(fwd);
      fwd.y = 0;
      fwd.normalize();
      const right = new this.THREE.Vector3().crossVectors(fwd, this.THREE.Object3D.DEFAULT_UP).normalize();
      const move = new this.THREE.Vector3();
      if (this.keys.has('KeyW') || this.keys.has('ArrowUp')) move.addScaledVector(fwd, speed);
      if (this.keys.has('KeyS') || this.keys.has('ArrowDown')) move.addScaledVector(fwd, -speed);
      if (this.keys.has('KeyD') || this.keys.has('ArrowRight')) move.addScaledVector(right, speed);
      if (this.keys.has('KeyA') || this.keys.has('ArrowLeft')) move.addScaledVector(right, -speed);
      if (move.lengthSq() > 0) {
        this.camera.position.add(move);
        this.controls.target.add(move);
      }
    }

    this.controls.update();

    // Gentle animated water ripples
    if (this.waterMesh) {
      const t = performance.now() * 0.0014;
      const pos = this.waterMesh.geometry.attributes.position;
      for (let i = 0; i < pos.count; i++) {
        const wx = pos.getX(i);
        const wz = pos.getZ(i);
        pos.setY(i, Math.sin(wx * 0.04 + t) * 0.32 + Math.cos(wz * 0.035 + t * 0.85) * 0.26);
      }
      pos.needsUpdate = true;
    }

    // Update location HUD
    const groves = this.activeGroves();
    if (groves.length) {
      const tx = this.controls.target.x, tz = this.controls.target.z;
      let nearest = groves[0], bestD = Infinity;
      for (const g of groves) {
        const d = Math.hypot(g.x * WORLD_SCALE - tx, g.z * WORLD_SCALE - tz);
        if (d < bestD) { bestD = d; nearest = g; }
      }
      this.hudLocation.textContent = `${this.layoutMode === 'semantic' ? 'Поляна смысла' : 'Роща'}: ${nearest.label} (${nearest.count})`;
    }

    this._renderMinimap();
    this.renderer.render(this.scene, this.camera);
  }
}
