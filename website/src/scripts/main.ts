// Page entry point: the few behaviours every page shares.
import { initDownload } from './download';
import { initKeyboardGroups } from './a11y';
import { initKeycaps } from './keycaps';
import { initNav } from './nav';
import { initReveal } from './reveal';
import { initStars } from './stars';
import { initTheme } from './theme';
import { initVideos } from './videos';

const motion = document.documentElement.classList.contains('motion');

initNav();
initTheme();
initKeyboardGroups();
initVideos(motion);
initStars();
initDownload();
initKeycaps();
if (motion) initReveal();
