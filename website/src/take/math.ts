// Small maths kit for the take: easing, analytic springs, noise and the camera path.

export const clamp = (v: number, a = 0, b = 1) => (v < a ? a : v > b ? b : v);
export const lerp = (a: number, b: number, t: number) => a + (b - a) * t;
export const inv = (a: number, b: number, v: number) => clamp((v - a) / (b - a));
export const smooth = (t: number) => t * t * (3 - 2 * t);
export const outQuart = (t: number) => 1 - (1 - clamp(t)) ** 4;
export const outExpo = (t: number) => (t >= 1 ? 1 : 1 - 2 ** (-10 * clamp(t)));
export const inOut = (t: number) => {
  const x = clamp(t);
  return x < 0.5 ? 4 * x * x * x : 1 - (-2 * x + 2) ** 3 / 2;
};

/** Step response of a spring, 0 to 1. `f` is speed in rad/s, `z` is damping (1 = no overshoot). */
export function spring(t: number, f = 9, z = 1): number {
  if (t <= 0) return 0;
  if (z >= 1) return 1 - Math.exp(-f * t) * (1 + f * t);
  const d = f * Math.sqrt(1 - z * z);
  return 1 - Math.exp(-z * f * t) * (Math.cos(d * t) + ((z * f) / d) * Math.sin(d * t));
}

/** Impulse response, for something knocked and left to settle. Peaks near 1. */
export function knock(t: number, f = 9, z = 0.16): number {
  if (t <= 0) return 0;
  return Math.exp(-z * f * t) * Math.sin(f * t);
}

export const hash = (n: number) => {
  const s = Math.sin(n * 127.1 + 311.7) * 43758.5453;
  return s - Math.floor(s);
};
export function noise(x: number, seed = 0): number {
  const i = Math.floor(x);
  return lerp(hash(i + seed * 57), hash(i + 1 + seed * 57), smooth(x - i));
}
