// The ES module the code-cache script looks for: a page script that is a module, with one import,
// so that the second run of the app reads both back from the code cache.
import { describe } from './describe.mjs'

const target = document.getElementById('node-version')
if (target) target.setAttribute('data-module', describe(['page', 'module']))
