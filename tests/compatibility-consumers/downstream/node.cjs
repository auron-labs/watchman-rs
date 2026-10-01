// A preload and a Metro fixture. Observe the installed fb-watchman client itself.
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const assert = require('node:assert/strict');
const watchman = require('fb-watchman');
const record = row => fs.appendFileSync(process.env.WM_TRACE, JSON.stringify(row) + '\n');
const command = watchman.Client.prototype.command;
watchman.Client.prototype.command = function(args, callback) {
  return command.call(this, args, (error, response) => {
    record({command: args, error: error ? String(error) : null, response});
    if (callback) callback(error, response);
  });
};
const emit = watchman.Client.prototype.emit;
watchman.Client.prototype.emit = function(event, ...args) {
  if (event === 'subscription') record({received: args[0]});
  if (event === 'error') record({connection_error: String(args[0])});
  return emit.call(this, event, ...args);
};

async function metro(root) {
  const Metro = require('metro');
  const {getDefaultConfig} = require('metro-config');
  fs.writeFileSync(path.join(root, 'index.js'), "console.log(require('./value'));\n");
  const value = path.join(root, 'value.js');
  fs.writeFileSync(value, "module.exports = 'WATCHMAN_BEFORE';\n");
  const config = await getDefaultConfig(root);
  config.projectRoot = root;
  config.watchFolders = [root, path.join(__dirname, 'node_modules/metro-runtime')];
  config.resolver.useWatchman = true;
  config.maxWorkers = 1;
  config.cacheStores = [];
  config.fileMapCacheDirectory = '/work/cache';
  const {httpServer} = await Metro.runServer(config, {host: '127.0.0.1', port: 0});
  try {
    const url = `http://127.0.0.1:${httpServer.address().port}/index.bundle?dev=true&minify=false`;
    async function bundle() {
      const response = await fetch(url);
      const body = await response.text();
      assert.equal(response.status, 200, body);
      return body;
    }
    assert.match(await bundle(), /WATCHMAN_BEFORE/);
    fs.writeFileSync(value + '.new', "module.exports = 'WATCHMAN_AFTER';\n");
    fs.renameSync(value + '.new', value);
    const deadline = Date.now() + 15000;
    let body;
    do {
      await new Promise(resolve => setTimeout(resolve, 100));
      body = await bundle();
    } while (!body.includes('WATCHMAN_AFTER') && Date.now() < deadline);
    assert.match(body, /WATCHMAN_AFTER/);
  } finally {
    await new Promise((resolve, reject) => httpServer.close(error => error ? reject(error) : resolve()));
  }
}

if (require.main === module) {
  metro(process.argv[2]).then(() => process.exit(0), error => {
    console.error(error);
    process.exit(1);
  });
}
