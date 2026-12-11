import { formatGaugeTick, formatNumber, getCatalog, type ResolvedLocale } from "../locale";
import { GaugeModel, type TransferColorPhase } from "./controller";
import { angleRadForFraction, dialDimensions, type DialDimensions } from "./geometry";

export type RgbTuple = readonly [number, number, number];

export interface ColorStop {
  readonly pos: number;
  readonly rgb: RgbTuple;
}

// Independently authored NetGauge palettes (oceanic cyan-emerald for download,
// luminous indigo-magenta for upload, warm amber for ping).
export const PALETTE_DOWNLOAD: readonly ColorStop[] = [
  { pos: 0, rgb: [14, 165, 233] },
  { pos: 0.55, rgb: [45, 212, 191] },
  { pos: 1, rgb: [74, 222, 128] },
];

export const PALETTE_UPLOAD: readonly ColorStop[] = [
  { pos: 0, rgb: [99, 102, 241] },
  { pos: 0.55, rgb: [168, 85, 247] },
  { pos: 1, rgb: [232, 121, 249] },
];

export interface GaugeTheme {
  readonly dark: boolean;
  readonly foregroundRgb: RgbTuple;
  readonly surfaceRgb: RgbTuple;
  readonly accentRgb: RgbTuple;
  readonly fontFamily: string;
}

export interface GlowInstrumentation {
  lastFraction: number;
  glowDrawn: boolean;
  lastRenderTimeMs: number;
}

export const MAX_CANVAS_DPR = 3;
export const MAX_BACKING_PX = 2048;

export function rgbAt(stops: readonly ColorStop[], pos: number): RgbTuple {
  const clamped = Math.min(Math.max(pos, 0), 1);
  for (let i = 0; i < stops.length - 1; i++) {
    const a = stops[i]!;
    const b = stops[i + 1]!;
    if (clamped <= b.pos) {
      const span = b.pos - a.pos;
      const ratio = span === 0 ? 0 : (clamped - a.pos) / span;
      return [
        a.rgb[0] + (b.rgb[0] - a.rgb[0]) * ratio,
        a.rgb[1] + (b.rgb[1] - a.rgb[1]) * ratio,
        a.rgb[2] + (b.rgb[2] - a.rgb[2]) * ratio,
      ];
    }
  }
  return stops[stops.length - 1]!.rgb;
}

export function rgbaStr(rgb: RgbTuple, alpha: number): string {
  return `rgba(${Math.round(rgb[0])}, ${Math.round(rgb[1])}, ${Math.round(rgb[2])}, ${alpha})`;
}

export function stopsForPhase(
  colorPhase: TransferColorPhase,
  useAccent: boolean,
  accentRgb: RgbTuple
): readonly ColorStop[] {
  if (useAccent) {
    const shade = (f: number): RgbTuple =>
      f <= 1
        ? [accentRgb[0] * f, accentRgb[1] * f, accentRgb[2] * f]
        : [
            accentRgb[0] + (255 - accentRgb[0]) * (f - 1),
            accentRgb[1] + (255 - accentRgb[1]) * (f - 1),
            accentRgb[2] + (255 - accentRgb[2]) * (f - 1),
          ];
    return [
      { pos: 0, rgb: shade(0.82) },
      { pos: 0.55, rgb: accentRgb },
      { pos: 1, rgb: shade(1.12) },
    ];
  }
  return colorPhase === "upload" ? PALETTE_UPLOAD : PALETTE_DOWNLOAD;
}

export function buildDitherMaskPixels(size = 64): Uint8ClampedArray<ArrayBuffer> {
  const buf = new ArrayBuffer(size * size * 4);
  const data = new Uint8ClampedArray(buf);
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      // Exact deterministic XOR hash from specification
      const w1 = Math.imul(x, 0x1f123bb5);
      const w2 = Math.imul(y, 0x5f356495);
      const w3 = Math.imul(x + y, 0x27d4eb2d);
      const word = (w1 ^ w2 ^ w3) >>> 0;
      const active = ((word >>> 16) & 255) < 128;
      if (active) {
        const idx = (y * size + x) * 4;
        data[idx] = 255;
        data[idx + 1] = 255;
        data[idx + 2] = 255;
        data[idx + 3] = 2; // one deterministic subtle alpha level
      }
    }
  }
  return data;
}

export class CanvasGaugeRenderer {
  private logicalW = 330;
  private logicalH = 330;
  private dpr = 1;
  private rafId: number | null = null;
  private staticCacheCanvas: HTMLCanvasElement | OffscreenCanvas | null = null;
  private staticCacheKey = "";
  private ditherTileCanvas: HTMLCanvasElement | OffscreenCanvas | null = null;
  private ditherTileKey = "";
  private glowCanvas: HTMLCanvasElement | OffscreenCanvas | null = null;

  public readonly instrumentation: GlowInstrumentation = {
    lastFraction: 0,
    glowDrawn: false,
    lastRenderTimeMs: 0,
  };

  constructor(
    private readonly canvas: HTMLCanvasElement,
    private readonly model: GaugeModel,
    private locale: ResolvedLocale,
    private theme: GaugeTheme
  ) {}

  setLocale(locale: ResolvedLocale): void {
    if (this.locale !== locale) {
      this.locale = locale;
      this.staticCacheKey = "";
      this.drawFrame(performance.now());
    }
  }

  setTheme(theme: GaugeTheme): void {
    this.theme = theme;
    this.staticCacheKey = "";
    this.ditherTileKey = "";
    this.drawFrame(performance.now());
  }

  resize(width: number, height: number, devicePixelRatio: number): void {
    const safeW = Math.max(120, Math.round(width));
    const safeH = Math.max(120, Math.round(height));
    const clampedDpr = Math.min(Math.max(devicePixelRatio || 1, 1), MAX_CANVAS_DPR);
    const maxScale = MAX_BACKING_PX / Math.max(safeW, safeH);
    const effDpr = Math.max(0.25, Math.min(clampedDpr, maxScale));

    this.logicalW = safeW;
    this.logicalH = safeH;
    this.dpr = effDpr;
    this.canvas.width = Math.min(MAX_BACKING_PX, Math.round(safeW * effDpr));
    this.canvas.height = Math.min(MAX_BACKING_PX, Math.round(safeH * effDpr));
    this.staticCacheKey = "";
    this.drawFrame(performance.now());
  }

  requestRender(): void {
    if (this.rafId !== null) return;
    if (typeof requestAnimationFrame === "undefined") {
      this.drawFrame(Date.now());
      return;
    }
    this.rafId = requestAnimationFrame((ts) => {
      this.rafId = null;
      this.drawFrame(ts);
      if (this.model.isAnimating) {
        this.requestRender();
      }
    });
  }

  stop(): void {
    if (this.rafId !== null && typeof cancelAnimationFrame !== "undefined") {
      cancelAnimationFrame(this.rafId);
      this.rafId = null;
    }
  }

  drawFrame(nowMs: number): void {
    const startPerf = typeof performance !== "undefined" ? performance.now() : nowMs;
    this.model.advance(nowMs);

    const ctx = this.canvas.getContext("2d");
    if (!ctx) return;

    const w = this.logicalW;
    const h = this.logicalH;
    const dims = dialDimensions(w, h);
    const fg = this.theme.foregroundRgb;
    const stops = stopsForPhase(
      this.model.colorPhase,
      this.model.useAccentColor,
      this.theme.accentRgb
    );

    ctx.save();
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);

    // 1. Static cached face (vignette + dither) and track
    this.drawCachedBaseLayer(ctx, w, h, dims, fg);

    // 2. Inner glow (dedicated composited layer, untouched when fraction == 0)
    const frac = this.model.fraction();
    this.instrumentation.lastFraction = frac;
    if (frac > 0) {
      this.drawGlowLayer(ctx, w, h, dims, stops, frac);
      this.instrumentation.glowDrawn = true;
    } else {
      this.instrumentation.glowDrawn = false;
    }

    // 3. Active segmented arc
    if (frac > 0) {
      this.drawActiveArc(ctx, dims, stops, frac);
    }

    // 4. Ticks and labels (static or morphing)
    this.drawTicks(ctx, dims, fg);

    // 5. Needle & hub
    this.drawNeedle(ctx, dims, fg, frac);

    // 6. Central numeric readout & unit/marker
    this.drawReadout(ctx, dims, fg, stops);

    ctx.restore();

    const endPerf = typeof performance !== "undefined" ? performance.now() : nowMs;
    this.instrumentation.lastRenderTimeMs = endPerf - startPerf;
  }

  private drawCachedBaseLayer(
    ctx: CanvasRenderingContext2D,
    w: number,
    h: number,
    dims: DialDimensions,
    fg: RgbTuple
  ): void {
    const morphing = this.model.scaleTransition.active;
    const cacheKey = `${w}x${h}@${this.dpr}:${fg.join(",")}:${this.model.scaleIndex}:${this.locale}:${morphing}`;

    if (morphing) {
      this.renderFaceAndTrack(ctx, dims, fg);
      return;
    }

    if (!this.staticCacheCanvas || this.staticCacheKey !== cacheKey) {
      const backingW = Math.round(w * this.dpr);
      const backingH = Math.round(h * this.dpr);
      const off = createOffscreen(backingW, backingH);
      const offCtx = off.getContext("2d") as CanvasRenderingContext2D | null;
      if (offCtx) {
        offCtx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
        this.renderFaceAndTrack(offCtx, dims, fg);
        this.staticCacheCanvas = off;
        this.staticCacheKey = cacheKey;
      }
    }

    if (this.staticCacheCanvas) {
      ctx.drawImage(this.staticCacheCanvas as CanvasImageSource, 0, 0, w, h);
    } else {
      this.renderFaceAndTrack(ctx, dims, fg);
    }
  }

  private renderFaceAndTrack(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    fg: RgbTuple
  ): void {
    // Radial vignette
    const grad = ctx.createRadialGradient(
      dims.cx,
      dims.cy,
      dims.rInner * 0.15,
      dims.cx,
      dims.cy,
      dims.rInner
    );
    const vignetteStops: readonly [number, number][] = [
      [0, 0],
      [0.28, 0.002],
      [0.52, 0.008],
      [0.72, 0.016],
      [0.88, 0.026],
      [1, 0.035],
    ];
    for (const [pos, alpha] of vignetteStops) {
      grad.addColorStop(pos, rgbaStr(fg, alpha));
    }
    ctx.save();
    ctx.beginPath();
    ctx.arc(dims.cx, dims.cy, dims.rInner, 0, 2 * Math.PI);
    ctx.fillStyle = grad;
    ctx.fill();

    // Deterministic 64x64 dither tile masked radially
    const tile = this.ensureDitherTile(fg);
    if (tile) {
      ctx.clip();
      const prevSmooth = ctx.imageSmoothingEnabled;
      ctx.imageSmoothingEnabled = false;
      const pattern = ctx.createPattern(tile as CanvasImageSource, "repeat");
      if (pattern) {
        ctx.fillStyle = pattern;
        ctx.fillRect(
          dims.cx - dims.rInner,
          dims.cy - dims.rInner,
          dims.rInner * 2,
          dims.rInner * 2
        );
      }
      ctx.imageSmoothingEnabled = prevSmooth;
    }
    ctx.restore();

    // Base track arc
    ctx.save();
    ctx.beginPath();
    ctx.lineCap = "butt";
    ctx.lineWidth = dims.ring;
    ctx.strokeStyle = rgbaStr(fg, 0.13);
    ctx.arc(dims.cx, dims.cy, dims.rMid, angleRadForFraction(0), angleRadForFraction(1));
    ctx.stroke();
    ctx.restore();
  }

  private ensureDitherTile(fg: RgbTuple): HTMLCanvasElement | OffscreenCanvas | null {
    const key = fg.join(",");
    if (this.ditherTileCanvas && this.ditherTileKey === key) {
      return this.ditherTileCanvas;
    }
    const tile = createOffscreen(64, 64);
    const tCtx = tile.getContext("2d") as CanvasRenderingContext2D | null;
    if (!tCtx) return null;

    const pixels = buildDitherMaskPixels(64);
    for (let i = 0; i < pixels.length; i += 4) {
      if (pixels[i + 3]! > 0) {
        pixels[i] = Math.round(fg[0]);
        pixels[i + 1] = Math.round(fg[1]);
        pixels[i + 2] = Math.round(fg[2]);
      }
    }
    if (typeof ImageData !== "undefined") {
      const imgData = new ImageData(pixels, 64, 64);
      tCtx.putImageData(imgData, 0, 0);
    }
    this.ditherTileCanvas = tile;
    this.ditherTileKey = key;
    return tile;
  }

  private drawGlowLayer(
    ctx: CanvasRenderingContext2D,
    w: number,
    h: number,
    dims: DialDimensions,
    stops: readonly ColorStop[],
    fraction: number
  ): void {
    const backingW = Math.round(w * this.dpr);
    const backingH = Math.round(h * this.dpr);
    if (!this.glowCanvas || this.glowCanvas.width !== backingW || this.glowCanvas.height !== backingH) {
      this.glowCanvas = createOffscreen(backingW, backingH);
    }
    const gCtx = this.glowCanvas.getContext("2d") as CanvasRenderingContext2D | null;
    if (!gCtx) return;

    const startAngle = angleRadForFraction(0);
    const endAngle = angleRadForFraction(fraction);
    const fullEndAngle = angleRadForFraction(1);

    gCtx.save();
    gCtx.setTransform(1, 0, 0, 1, 0, 0);
    gCtx.clearRect(0, 0, backingW, backingH);
    gCtx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);

    // Clip to active wedge & glow annulus
    gCtx.beginPath();
    gCtx.arc(dims.cx, dims.cy, dims.glowOuter, startAngle, endAngle);
    gCtx.arc(dims.cx, dims.cy, dims.glowInner, endAngle, startAngle, true);
    gCtx.closePath();
    gCtx.clip();

    // Linear color gradient anchored to full-scale endpoint chord
    const x0 = dims.cx + dims.rMid * Math.cos(startAngle);
    const y0 = dims.cy + dims.rMid * Math.sin(startAngle);
    const x1 = dims.cx + dims.rMid * Math.cos(fullEndAngle);
    const y1 = dims.cy + dims.rMid * Math.sin(fullEndAngle);
    const colorGrad = gCtx.createLinearGradient(x0, y0, x1, y1);
    for (const s of stops) {
      colorGrad.addColorStop(s.pos, rgbaStr(s.rgb, 1));
    }
    gCtx.fillStyle = colorGrad;
    gCtx.fillRect(0, 0, w, h);

    // Mask with radial opacity stops using destination-in compositing
    gCtx.globalCompositeOperation = "destination-in";
    const alphaGrad = gCtx.createRadialGradient(
      dims.cx,
      dims.cy,
      dims.glowInner,
      dims.cx,
      dims.cy,
      dims.glowOuter
    );
    const glowAlphaStops: readonly [number, number][] = [
      [0, 0],
      [0.3, 0.02],
      [0.58, 0.12],
      [0.8, 0.34],
      [1, 0.6],
    ];
    for (const [pos, alpha] of glowAlphaStops) {
      alphaGrad.addColorStop(pos, `rgba(0,0,0,${alpha})`);
    }
    gCtx.fillStyle = alphaGrad;
    gCtx.fillRect(0, 0, w, h);
    gCtx.restore();

    ctx.drawImage(this.glowCanvas as CanvasImageSource, 0, 0, w, h);
  }

  private drawActiveArc(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    stops: readonly ColorStop[],
    fraction: number
  ): void {
    const segments = Math.max(2, Math.floor(110 * fraction));
    ctx.save();
    ctx.lineCap = "butt";
    ctx.lineWidth = dims.ring;
    for (let i = 0; i < segments; i++) {
      const start = (fraction * i) / segments;
      const end = (fraction * (i + 1)) / segments;
      const rgb = rgbAt(stops, (start + end) / 2);
      ctx.beginPath();
      ctx.strokeStyle = rgbaStr(rgb, 1);
      ctx.arc(
        dims.cx,
        dims.cy,
        dims.rMid,
        angleRadForFraction(start) - 0.004,
        angleRadForFraction(end) + 0.004
      );
      ctx.stroke();
    }
    ctx.restore();
  }

  private drawTicks(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    fg: RgbTuple
  ): void {
    const frames = this.model.tickFrames(dims);
    ctx.save();
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.lineWidth = Math.max(1, dims.s * 0.005);
    ctx.font = `700 ${dims.labelSize}px ${this.theme.fontFamily}`;

    for (const frame of frames) {
      if (frame.opacity <= 0) continue;
      const [ox, oy, ix, iy, lx, ly] = frame.geometry;
      ctx.beginPath();
      ctx.strokeStyle = rgbaStr(fg, 0.3 * frame.opacity);
      ctx.moveTo(dims.cx + ox, dims.cy + oy);
      ctx.lineTo(dims.cx + ix, dims.cy + iy);
      ctx.stroke();

      const scaleMax =
        frame.scaleIndex === 2 ? 10000 : frame.scaleIndex === 0 ? 100 : 1000;
      const label = formatGaugeTick(frame.value, scaleMax, this.locale);
      ctx.fillStyle = rgbaStr(fg, 0.8 * frame.opacity);
      ctx.fillText(label, dims.cx + lx, dims.cy + ly);
    }
    ctx.restore();
  }

  private drawNeedle(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    fg: RgbTuple,
    fraction: number
  ): void {
    const angle = angleRadForFraction(fraction);
    ctx.save();
    ctx.translate(dims.cx, dims.cy);
    ctx.rotate(angle);
    ctx.beginPath();
    ctx.moveTo(dims.needleTip, 0);
    ctx.lineTo(0, -dims.needleHalf);
    ctx.lineTo(-dims.needleTail, 0);
    ctx.lineTo(0, dims.needleHalf);
    ctx.closePath();

    const grad = ctx.createLinearGradient(-dims.needleTail, 0, dims.needleTip, 0);
    grad.addColorStop(0, rgbaStr(fg, 0.3));
    grad.addColorStop(1, rgbaStr(fg, 0.9));
    ctx.fillStyle = grad;
    ctx.fill();
    ctx.restore();

    ctx.save();
    ctx.beginPath();
    ctx.fillStyle = rgbaStr(fg, 0.85);
    ctx.arc(dims.cx, dims.cy, dims.hubOuter, 0, 2 * Math.PI);
    ctx.fill();

    ctx.beginPath();
    ctx.fillStyle = rgbaStr(this.theme.surfaceRgb, 1);
    ctx.arc(dims.cx, dims.cy, dims.hubInner, 0, 2 * Math.PI);
    ctx.fill();
    ctx.restore();
  }

  private drawReadout(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    fg: RgbTuple,
    stops: readonly ColorStop[]
  ): void {
    const catalog = getCatalog(this.locale);
    const pingVal = this.model.pingValue;
    const pingPhase = this.model.phase === "ping" && pingVal !== null;
    const pingText = formatNumber(pingVal ?? 0, this.model.decimals, this.locale);
    const speedText = formatNumber(this.model.value, this.model.decimals, this.locale);

    if (this.model.crossfadeActive) {
      const [pingOpacity, speedOpacity] = this.model.crossfadeOpacities();
      this.drawReadoutGroup(ctx, dims, fg, stops, pingText, catalog.unitMs, pingOpacity, false);
      this.drawReadoutGroup(ctx, dims, fg, stops, speedText, catalog.unitMbps, speedOpacity, true);
      return;
    }

    if (this.model.phase === "ping" && pingVal === null) {
      this.drawReadoutGroup(
        ctx,
        dims,
        fg,
        stops,
        catalog.missingValue,
        catalog.unitMs,
        1,
        false
      );
      return;
    }

    this.drawReadoutGroup(
      ctx,
      dims,
      fg,
      stops,
      pingPhase ? pingText : speedText,
      pingPhase ? catalog.unitMs : catalog.unitMbps,
      1,
      !pingPhase
    );
  }

  private drawReadoutGroup(
    ctx: CanvasRenderingContext2D,
    dims: DialDimensions,
    fg: RgbTuple,
    stops: readonly ColorStop[],
    valueText: string,
    unitText: string,
    opacity: number,
    showMarker: boolean
  ): void {
    if (opacity <= 0) return;

    const valueY = dims.cy + 0.223 * dims.s;
    const unitY = dims.cy + 0.335 * dims.s;
    const valueFontPx = 0.098 * dims.s;
    const unitFontPx = 0.048 * dims.s;

    ctx.save();
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";
    ctx.font = `300 ${valueFontPx}px ${this.theme.fontFamily}`;
    ctx.fillStyle = rgbaStr(fg, opacity);
    ctx.fillText(valueText, dims.cx, valueY);

    ctx.font = `500 ${unitFontPx}px ${this.theme.fontFamily}`;
    const unitMetrics = ctx.measureText(unitText);
    const unitWidth = unitMetrics.width;

    if (!showMarker) {
      ctx.fillStyle = rgbaStr(fg, 0.78 * opacity);
      ctx.fillText(unitText, dims.cx, unitY);
      ctx.restore();
      return;
    }

    const markerSize = 0.044 * dims.s;
    const markerGap = 0.012 * dims.s;
    const groupWidth = markerSize + markerGap + unitWidth;
    const markerCx = dims.cx - groupWidth / 2 + markerSize / 2;
    const unitCenterX = markerCx + markerSize / 2 + markerGap + unitWidth / 2;

    this.drawTransferMarker(ctx, markerCx, unitY, markerSize, stops, opacity);
    ctx.fillStyle = rgbaStr(fg, 0.78 * opacity);
    ctx.fillText(unitText, unitCenterX, unitY);
    ctx.restore();
  }

  private drawTransferMarker(
    ctx: CanvasRenderingContext2D,
    cx: number,
    cy: number,
    markerSize: number,
    stops: readonly ColorStop[],
    opacity: number
  ): void {
    const color = rgbAt(stops, 0.55);
    const radius = markerSize * 0.42;
    const dir = this.model.colorPhase === "download" ? 1 : -1;
    const stem = markerSize * 0.2;
    const head = markerSize * 0.13;

    ctx.save();
    ctx.strokeStyle = rgbaStr(color, opacity);
    ctx.lineWidth = Math.max(1, markerSize * 0.085);
    ctx.lineCap = "round";
    ctx.lineJoin = "round";

    ctx.beginPath();
    ctx.arc(cx, cy, radius, 0, 2 * Math.PI);
    ctx.stroke();

    ctx.beginPath();
    ctx.moveTo(cx, cy - stem * dir);
    ctx.lineTo(cx, cy + stem * dir);
    ctx.moveTo(cx - head, cy + (stem - head) * dir);
    ctx.lineTo(cx, cy + stem * dir);
    ctx.lineTo(cx + head, cy + (stem - head) * dir);
    ctx.stroke();
    ctx.restore();
  }
}

function createOffscreen(width: number, height: number): HTMLCanvasElement | OffscreenCanvas {
  if (typeof OffscreenCanvas !== "undefined") {
    return new OffscreenCanvas(width, height);
  }
  const el = document.createElement("canvas");
  el.width = width;
  el.height = height;
  return el;
}
