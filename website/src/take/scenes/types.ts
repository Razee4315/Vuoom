import type { View } from '../gfx';
import type { Tone } from '../palette';

export type SceneId = 'record' | 'zoom' | 'pointer' | 'voice' | 'cut' | 'export';

/** The visitor's pointer in scene pixels. `idle` is seconds since it last moved. */
export interface Input {
  x: number;
  y: number;
  idle: number;
}

export interface Scene {
  id: SceneId;
  color: string;
  tone: Tone;
  /** Restart from the top, called as the camera sets off. */
  enter(): void;
  update(dt: number, v: View, input: Input | null): void;
  draw(v: View): void;
  /** A click in scene pixels. Return true if the scene used it. */
  click?(x: number, y: number, v: View): boolean;
  /** A moment that reads well as a still, for reduced motion. */
  still: number;
}
