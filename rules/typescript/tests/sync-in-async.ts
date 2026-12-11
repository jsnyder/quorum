// Test fixture: sync-in-async rule should match synchronous fs calls inside async functions
import * as fs from 'fs';
import { existsSync } from 'fs';

async function loadConfig() {
  const data = fs.readFileSync('/etc/config.json');
  return JSON.parse(data.toString());
}

// match: bare call after a named import, in an exported async function
export async function probe() {
  return existsSync('/tmp/x');
}

// match: async method
class Loader {
  async load() {
    return fs.statSync('/tmp/x');
  }
}

// no-match: sync function
function loadSync() {
  return fs.readFileSync('/etc/config.json');
}

// no-match: sync callback inside an async function (nearest function decides)
async function each(paths: string[]) {
  paths.forEach((p) => fs.unlinkSync(p));
}

// no-match: a non-async arrow whose name merely says async
const asyncHandler = () => { fs.readFileSync('config.json'); };
