export function clamp(value: number, min: number, max: number): number {
  if (value <= min) return min;
  if (value >= max) return max;
  return value;
}

export function linearWindow(t: number, a: number, b: number): number {
  if (t <= a) return 0;
  if (t >= b) return 1;
  return (t - a) / (b - a);
}

export function smoothstep(u: number): number {
  const c = clamp(u, 0, 1);
  return c * c * (3 - 2 * c);
}

export function smoothWindow(t: number, a: number, b: number): number {
  return smoothstep(linearWindow(t, a, b));
}

export function easeOutCubic(u: number): number {
  const c = clamp(u, 0, 1);
  return 1 - Math.pow(1 - c, 3);
}

export function reversedEaseOutCubic(u: number): number {
  const c = clamp(u, 0, 1);
  return 1 - Math.pow(c, 3);
}

export function smootherstep(u: number): number {
  const c = clamp(u, 0, 1);
  return c * c * c * (c * (c * 6 - 15) + 10);
}

export function easeInOutCubic(u: number): number {
  const c = clamp(u, 0, 1);
  return c < 0.5 ? 4 * c * c * c : 1 - Math.pow(-2 * c + 2, 3) / 2;
}
