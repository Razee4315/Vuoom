import { cutScene } from './cut';
import { exportScene } from './export';
import { pointerScene } from './pointer';
import { recordScene } from './record';
import type { Scene, SceneId } from './types';
import { voiceScene } from './voice';
import { zoomScene } from './zoom';

/** In the order the camera visits them. */
export const ORDER: SceneId[] = ['record', 'zoom', 'pointer', 'voice', 'cut', 'export'];

const MAKE: Record<SceneId, () => Scene> = {
  record: recordScene,
  zoom: zoomScene,
  pointer: pointerScene,
  voice: voiceScene,
  cut: cutScene,
  export: exportScene,
};
export const makeScene = (id: SceneId): Scene => MAKE[id]();
