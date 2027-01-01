// Preview client: receives composited RGBA frames over the localhost WebSocket and draws
// them to a canvas. Frame format (little-endian trailer):
//   [ RGBA pixels ][ stride u32 | height u32 | width u32 | frame# u32 | t_ns u64 ]
// See docs/05-Compositing-and-Preview.md and crate vuoom-preview::protocol.

import { isMock } from "./bridge";

const META_LEN = 24;
const RECONNECT_BACKOFF_MS = 1000;

const BLIT_VS = `#version 300 es
out vec2 v_uv;
void main() {
  float x = float((gl_VertexID & 1) << 2) - 1.0;
  float y = float((gl_VertexID & 2) << 1) - 1.0;
  v_uv = vec2((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
  gl_Position = vec4(x, y, 0.0, 1.0);
}`;

const BLIT_FS = `#version 300 es
precision mediump float;
in vec2 v_uv;
uniform sampler2D u_tex;
out vec4 o_color;
void main() {
  o_color = vec4(texture(u_tex, v_uv).rgb, 1.0);
}`;

interface PreviewFrame {
  width: number;
  height: number;
  stride: number;
  pixels: Uint8Array<ArrayBuffer>;
}

function parseFrame(buf: ArrayBuffer): PreviewFrame | null {
  if (buf.byteLength < META_LEN) return null;
  const view = new DataView(buf);
  const n = buf.byteLength;
  const stride = view.getUint32(n - 24, true);
  const height = view.getUint32(n - 20, true);
  const width = view.getUint32(n - 16, true);
  if (width === 0 || height === 0 || stride < width * 4) return null;
  const payloadLen = n - META_LEN;
  if (payloadLen < stride * (height - 1) + width * 4) return null;
  // frame# (n-12) and t_ns (n-8) are available for playback timing later.
  const pixels = new Uint8Array(buf, 0, payloadLen);
  return { width, height, stride, pixels };
}

function compileShader(gl: WebGL2RenderingContext, type: number, source: string): WebGLShader | null {
  const shader = gl.createShader(type);
  if (!shader) return null;
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    gl.deleteShader(shader);
    return null;
  }
  return shader;
}

function createBlitProgram(gl: WebGL2RenderingContext): WebGLProgram | null {
  const vs = compileShader(gl, gl.VERTEX_SHADER, BLIT_VS);
  if (!vs) return null;
  const fs = compileShader(gl, gl.FRAGMENT_SHADER, BLIT_FS);
  if (!fs) {
    gl.deleteShader(vs);
    return null;
  }
  const prog = gl.createProgram();
  if (!prog) {
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    return null;
  }
  gl.attachShader(prog, vs);
  gl.attachShader(prog, fs);
  gl.linkProgram(prog);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
    gl.deleteProgram(prog);
    return null;
  }
  return prog;
}

// Validate WebGL2 + shader linking once on a 1x1 scratch canvas so a broken driver never
// locks the real stage <canvas> into a failed WebGL context (preventing 2D fallback).
let webgl2Usable: boolean | null = null;
function canUseWebGL2(): boolean {
  if (webgl2Usable !== null) return webgl2Usable;
  try {
    const probe = document.createElement("canvas");
    probe.width = 1;
    probe.height = 1;
    const gl = probe.getContext("webgl2", {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
      preserveDrawingBuffer: true,
    });
    if (!gl) {
      webgl2Usable = false;
      return false;
    }
    const prog = createBlitProgram(gl);
    if (prog) gl.deleteProgram(prog);
    gl.getExtension("WEBGL_lose_context")?.loseContext();
    webgl2Usable = prog !== null;
  } catch {
    webgl2Usable = false;
  }
  return webgl2Usable;
}

/** Streams composited preview frames from the Rust engine into a `<canvas>`. */
export class PreviewClient implements PreviewSource {
  private ws: WebSocket | null = null;
  private canvas: HTMLCanvasElement | null = null;
  private ctx2d: CanvasRenderingContext2D | null = null;
  private gl: WebGL2RenderingContext | null = null;
  private glProg: WebGLProgram | null = null;
  private glTex: WebGLTexture | null = null;
  private glVao: WebGLVertexArrayObject | null = null;
  private glLost = false;
  private texW = 0;
  private texH = 0;
  private shrinkAllowed = false;
  private canvasRo: ResizeObserver | null = null;
  private canvasObserved = false;
  private scratchBuf: Uint8ClampedArray<ArrayBuffer> | null = null;
  private scratchImg: ImageData | null = null;
  private aspect = 0;
  private onAspect: ((aspect: number) => void) | null = null;
  private onReconnectCb: (() => void) | null = null;
  private onReplaced: ((canvas: HTMLCanvasElement) => void) | null = null;
  private port = 0;
  private token = "";
  private reconnectTimer: number | undefined;
  private closed = true; // true once disconnect() is called, suppresses reconnects
  private needsRefresh = false;
  private needsReopen = false;
  // Frames can arrive faster than the screen refreshes (live preview, fast scrubbing): keep
  // only the newest and draw it on the next animation frame, so none is drawn for nothing.
  private pending: ArrayBuffer | null = null;
  private raf = 0;

  private onVisibility = (): void => {
    if (document.hidden) {
      if (this.raf) {
        cancelAnimationFrame(this.raf);
        this.raf = 0;
      }
      if (this.reconnectTimer !== undefined) {
        clearTimeout(this.reconnectTimer);
        this.reconnectTimer = undefined;
      }
      return;
    }
    if (this.closed || !this.port) return;
    const gone = !this.ws || this.ws.readyState === WebSocket.CLOSED || this.ws.readyState === WebSocket.CLOSING;
    if (gone || this.needsReopen) {
      this.needsReopen = false;
      this.open();
    } else {
      if (this.pending && !this.raf) this.scheduleDraw();
      if (this.needsRefresh) {
        this.needsRefresh = false;
        this.onReconnectCb?.();
      }
    }
  };

  private onContextLost = (ev: Event): void => {
    ev.preventDefault();
    this.glLost = true;
    this.glProg = null;
    this.glTex = null;
    this.glVao = null;
    this.texW = 0;
    this.texH = 0;
  };

  private onContextRestored = (): void => {
    this.glLost = false;
    if (!this.gl || !this.initGLResources(this.gl)) this.fallBackTo2D();
    // The new surface is empty, and the engine skips a frame it has already sent. A fresh
    // connection starts with the latest one.
    if (!this.closed && !document.hidden) this.open();
    else this.needsReopen = true;
  };

  /** Give up on WebGL. A canvas that once had a WebGL context can never get a 2D one, so an
   *  identical canvas takes its place. */
  private fallBackTo2D(): void {
    webgl2Usable = false;
    this.teardownGL();
    this.glLost = false;
    const old = this.canvas;
    if (!old) return;
    const watched = this.canvasObserved;
    this.unbindCanvasWatchers();
    const fresh = old.cloneNode(false) as HTMLCanvasElement;
    old.replaceWith(fresh);
    this.canvas = fresh;
    this.init2D(fresh);
    if (watched) this.bindCanvasWatchers();
    this.onReplaced?.(fresh);
  }

  /** Bind the canvas frames will be drawn into. */
  attach(canvas: HTMLCanvasElement): void {
    if (this.canvas === canvas) {
      if (!this.closed) this.bindCanvasWatchers();
      return;
    }
    this.detach();
    this.canvas = canvas;
    this.shrinkAllowed = false;
    if (!canUseWebGL2()) this.init2D(canvas);
    else if (!this.initWebGL2(canvas)) this.fallBackTo2D();
    if (!this.closed) this.bindCanvasWatchers();
    if (this.pending && !document.hidden && !this.raf) {
      this.scheduleDraw();
    }
  }

  /** Release canvas contexts, GPU handles, observers, and scratch buffers. */
  detach(): void {
    this.unbindCanvasWatchers();
    this.teardownGL();
    this.ctx2d = null;
    this.scratchBuf = null;
    this.scratchImg = null;
    this.canvas = null;
    this.glLost = false;
    this.shrinkAllowed = false;
  }

  /** Notified with the frame aspect ratio (width / height) when it first changes,
   *  lets the UI size the preview frame so there is no letterbox to misalign overlays. */
  onAspectChange(cb: (aspect: number) => void): void {
    this.onAspect = cb;
  }

  /** Notified whenever the preview socket opens (including after hidden-window recovery)
   *  or a WebGL context restores, so the editor can request a fresh frame. */
  onReconnect(cb: () => void): void {
    this.onReconnectCb = cb;
  }

  /** Told when the canvas had to be swapped for a fresh one (see `fallBackTo2D`). */
  onCanvasReplaced(cb: (canvas: HTMLCanvasElement) => void): void {
    this.onReplaced = cb;
  }

  private initWebGL2(canvas: HTMLCanvasElement): boolean {
    const baseOpts: WebGLContextAttributes = {
      alpha: false,
      antialias: false,
      depth: false,
      stencil: false,
      preserveDrawingBuffer: true,
    };
    let gl: WebGL2RenderingContext | null = null;
    try {
      gl =
        canvas.getContext("webgl2", { ...baseOpts, desynchronized: true }) ??
        canvas.getContext("webgl2", baseOpts);
    } catch {
      gl = null;
    }
    if (!gl) return false;
    if (!this.initGLResources(gl)) return false;
    this.gl = gl;
    this.glLost = false;
    return true;
  }

  private initGLResources(gl: WebGL2RenderingContext): boolean {
    const prog = createBlitProgram(gl);
    const tex = gl.createTexture();
    const vao = gl.createVertexArray();
    if (!prog || !tex || !vao) {
      if (prog) gl.deleteProgram(prog);
      if (tex) gl.deleteTexture(tex);
      if (vao) gl.deleteVertexArray(vao);
      return false;
    }
    gl.useProgram(prog);
    const loc = gl.getUniformLocation(prog, "u_tex");
    if (loc) gl.uniform1i(loc, 0);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 4);
    gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, 0);

    this.glProg = prog;
    this.glTex = tex;
    this.glVao = vao;
    this.texW = 0;
    this.texH = 0;
    return true;
  }

  private teardownGL(): void {
    const gl = this.gl;
    if (gl && !gl.isContextLost()) {
      if (this.glTex) gl.deleteTexture(this.glTex);
      if (this.glProg) gl.deleteProgram(this.glProg);
      if (this.glVao) gl.deleteVertexArray(this.glVao);
    }
    this.glTex = null;
    this.glProg = null;
    this.glVao = null;
    this.gl = null;
    this.texW = 0;
    this.texH = 0;
  }

  private init2D(canvas: HTMLCanvasElement): void {
    try {
      this.ctx2d =
        canvas.getContext("2d", { alpha: false, desynchronized: true }) ??
        canvas.getContext("2d");
    } catch {
      this.ctx2d = canvas.getContext("2d");
    }
  }

  private bindCanvasWatchers(): void {
    const canvas = this.canvas;
    if (!canvas || this.canvasObserved) return;
    this.canvasObserved = true;
    canvas.addEventListener("webglcontextlost", this.onContextLost);
    canvas.addEventListener("webglcontextrestored", this.onContextRestored);
    if (typeof ResizeObserver === "function") {
      this.canvasRo = new ResizeObserver(() => {
        this.shrinkAllowed = true;
      });
      this.canvasRo.observe(canvas);
    }
  }

  private unbindCanvasWatchers(): void {
    if (!this.canvasObserved) return;
    this.canvasObserved = false;
    if (this.canvas) {
      this.canvas.removeEventListener("webglcontextlost", this.onContextLost);
      this.canvas.removeEventListener("webglcontextrestored", this.onContextRestored);
    }
    this.canvasRo?.disconnect();
    this.canvasRo = null;
  }

  /** Connect to the engine's preview server on `port` with its per-session auth `token`
   *  (both from the Rust side). The token is required in the URL path or the engine refuses
   *  the connection. The socket auto-reconnects with a short backoff if the engine drops it,
   *  until `disconnect()`. Idempotent: connecting again with the same port/token while the
   *  socket is open (or being open already) is a no-op, so callers can hook the stream
   *  early and refresh the call later without churning the connection. */
  connect(port: number, token: string): void {
    if (this.ws && this.port === port && this.token === token && !this.closed) return;
    this.disconnect();
    this.port = port;
    this.token = token;
    this.closed = false;
    document.addEventListener("visibilitychange", this.onVisibility);
    this.bindCanvasWatchers();
    if (!document.hidden) this.open();
  }

  private open(retrying = false): void {
    if (this.reconnectTimer !== undefined) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = undefined;
    }
    this.closeSocket();
    let firstFrameAt: number | undefined;
    const ws = new WebSocket(`ws://127.0.0.1:${this.port}/ws/${this.token}`);
    ws.binaryType = "arraybuffer";
    ws.onopen = () => {
      if (this.ws !== ws) return;
      if (document.hidden) {
        this.needsRefresh = true;
        return;
      }
      this.needsRefresh = false;
      this.onReconnectCb?.();
    };
    ws.onmessage = (ev) => {
      if (!(ev.data instanceof ArrayBuffer)) return;
      firstFrameAt ??= performance.now();
      this.queue(ev.data);
    };
    ws.onclose = () => {
      if (this.ws !== ws) return;
      this.ws = null;
      // Retry a working stream promptly. A reconnect can replay a frame and drop
      // immediately, so require a stable connection before another prompt retry.
      const stable = firstFrameAt !== undefined && (!retrying || performance.now() - firstFrameAt >= RECONNECT_BACKOFF_MS);
      this.scheduleReconnect(stable ? 0 : RECONNECT_BACKOFF_MS);
    };
    ws.onerror = () => {
      try {
        ws.close();
      } catch {
        /* already closing */
      }
    };
    this.ws = ws;
  }

  private scheduleReconnect(delay: number): void {
    if (this.closed || this.reconnectTimer !== undefined || !this.port || document.hidden) return;
    this.reconnectTimer = window.setTimeout(() => {
      this.reconnectTimer = undefined;
      if (!this.closed && !document.hidden) this.open(true);
    }, delay);
  }

  private closeSocket(): void {
    const ws = this.ws;
    if (ws) {
      ws.onopen = null;
      ws.onclose = null;
      ws.onerror = null;
      ws.onmessage = null;
      try {
        ws.close();
      } catch {
        /* already closing */
      }
      this.ws = null;
    }
  }

  /** Close the connection and stop reconnecting. */
  disconnect(): void {
    this.closed = true;
    document.removeEventListener("visibilitychange", this.onVisibility);
    this.unbindCanvasWatchers();
    if (this.raf) cancelAnimationFrame(this.raf);
    this.raf = 0;
    this.pending = null;
    this.scratchBuf = null;
    this.scratchImg = null;
    if (this.reconnectTimer !== undefined) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = undefined;
    }
    this.closeSocket();
  }

  private scheduleDraw(): void {
    if (this.raf || document.hidden) return;
    this.raf = requestAnimationFrame(() => {
      this.raf = 0;
      if (document.hidden) return;
      const next = this.pending;
      this.pending = null;
      if (next) this.draw(next);
    });
  }

  private queue(buf: ArrayBuffer): void {
    this.pending = buf;
    if (document.hidden || this.raf) return;
    this.scheduleDraw();
  }

  private unpackRows(pixels: Uint8Array<ArrayBuffer>, width: number, height: number, stride: number): Uint8ClampedArray<ArrayBuffer> {
    const rowBytes = width * 4;
    const needed = rowBytes * height;
    if (!this.scratchBuf || this.scratchBuf.byteLength !== needed) {
      this.scratchBuf = new Uint8ClampedArray(needed);
      this.scratchImg = new ImageData(this.scratchBuf, width, height);
    } else if (!this.scratchImg || this.scratchImg.width !== width || this.scratchImg.height !== height) {
      this.scratchImg = new ImageData(this.scratchBuf, width, height);
    }
    const dst = this.scratchBuf;
    for (let y = 0; y < height; y++) {
      const src = y * stride;
      dst.set(pixels.subarray(src, src + rowBytes), y * rowBytes);
    }
    return dst;
  }

  private drawWebGL2(frame: PreviewFrame): boolean {
    const gl = this.gl;
    const canvas = this.canvas;
    if (!gl || !canvas || this.glLost || !this.glProg || !this.glTex || !this.glVao) return false;
    if (gl.isContextLost()) {
      this.glLost = true;
      return true;
    }
    const { width, height, stride, pixels } = frame;
    const rowBytes = width * 4;
    try {
      const frameAspect = width / height;
      const canvasW = canvas.width;
      const canvasH = canvas.height;
      const aspectChanged = canvasH <= 0 || Math.abs(frameAspect - canvasW / canvasH) > 2e-3;
      const needsResize =
        this.texW === 0 ||
        canvasW === 0 ||
        canvasH === 0 ||
        aspectChanged ||
        width > canvasW ||
        height > canvasH ||
        (this.shrinkAllowed && (width !== canvasW || height !== canvasH));

      if (needsResize) {
        canvas.width = width;
        canvas.height = height;
        this.shrinkAllowed = false;
      }

      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.glTex);
      if (width !== this.texW || height !== this.texH) {
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, width, height, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
        this.texW = width;
        this.texH = height;
      }

      if (stride === rowBytes) {
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
      } else if ((stride & 3) === 0) {
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, stride >>> 2);
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
      } else {
        const unpacked = this.unpackRows(pixels, width, height, stride);
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, unpacked);
      }

      gl.viewport(0, 0, canvas.width, canvas.height);
      gl.useProgram(this.glProg);
      gl.bindVertexArray(this.glVao);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      return true;
    } catch {
      this.fallBackTo2D();
      return false;
    }
  }

  private draw2D(frame: PreviewFrame): void {
    const canvas = this.canvas;
    const ctx = this.ctx2d;
    if (!canvas || !ctx) return;
    const { width, height, stride, pixels } = frame;
    const rowBytes = width * 4;
    let img: ImageData;
    if (stride === rowBytes) {
      // Tightly packed (the usual case): zero-copy ImageData view over the received bytes.
      const packed = new Uint8ClampedArray(pixels.buffer, pixels.byteOffset, rowBytes * height);
      img = new ImageData(packed, width, height);
    } else {
      // Padded stride: unpack rows into the cached scratch buffer/ImageData.
      this.unpackRows(pixels, width, height, stride);
      img = this.scratchImg!;
    }
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    ctx.putImageData(img, 0, 0);
  }

  private draw(buf: ArrayBuffer): void {
    const frame = parseFrame(buf);
    if (!frame || !this.canvas) return;
    if (!this.drawWebGL2(frame)) {
      this.draw2D(frame);
    }

    const aspect = frame.width / frame.height;
    if (Math.abs(aspect - this.aspect) > 1e-3) {
      this.aspect = aspect;
      this.onAspect?.(aspect);
    }
  }
}

/** What the editor and the record panel need from a preview client. */
export interface PreviewSource {
  attach(canvas: HTMLCanvasElement): void;
  detach?(): void;
  onAspectChange(cb: (aspect: number) => void): void;
  onReconnect?(cb: () => void): void;
  onCanvasReplaced?(cb: (canvas: HTMLCanvasElement) => void): void;
  connect(port: number, token: string): void;
  disconnect(): void;
}

let mockFactory: (() => PreviewSource) | null = null;
/** Hand over the mock preview (see mock/install.ts). */
export function installMockPreview(factory: () => PreviewSource): void {
  mockFactory = factory;
}

/** Preview client factory: the real WebSocket client in the app, the mock in a browser. */
export function createPreviewClient(): PreviewSource {
  if (!isMock) return new PreviewClient();
  if (!mockFactory) throw new Error("the mock preview was used before it was installed");
  return mockFactory();
}
