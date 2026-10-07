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
  if (event === 'error') record({connection_error: String(args[0]), connection_error_code: args[0]?.code});
  return emit.call(this, event, ...args);
};

async function metro(root) {
  const recovering = process.argv[3] === 'recover';
  const Metro = require('metro');
  const {getDefaultConfig} = require('metro-config');
  const app = path.join(root, 'app');
  const shared = path.join(root, 'shared');
  const entry = path.join(app, 'index.js');
  const value = path.join(app, 'value.js');
  const extra = path.join(app, 'extra.js');
  const sharedValue = path.join(shared, 'value.js');
  if (!recovering) {
    fs.mkdirSync(app);
    fs.mkdirSync(shared);
    fs.writeFileSync(entry, "console.log(require('./value'), require('../shared/value'));\n");
    fs.writeFileSync(value, "module.exports = 'WATCHMAN_BEFORE';\n");
    fs.writeFileSync(sharedValue, "module.exports = 'WATCHMAN_SHARED_BEFORE';\n");
  }
  const startupCursor = fs.readFileSync(process.env.WM_TRACE, 'utf8').trim().split('\n').filter(Boolean).length;
  const config = await getDefaultConfig(app);
  config.projectRoot = app;
  config.watchFolders = [app, shared, path.join(__dirname, 'node_modules/metro-runtime')];
  config.resolver.useWatchman = true;
  config.maxWorkers = 1;
  config.cacheStores = [];
  config.fileMapCacheDirectory = '/work/cache';
  const {httpServer} = await Metro.runServer(config, {host: '127.0.0.1', port: 0});
  try {
    const url = `http://127.0.0.1:${httpServer.address().port}/index.bundle?dev=true&minify=false`;
    const rows = () => fs.readFileSync(process.env.WM_TRACE, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
    const outcomes = recovering ? JSON.parse(fs.readFileSync('/work/results/scenarios.json', 'utf8')) : {};
    function scenario(name, value) {
      assert.equal(Object.hasOwn(outcomes, name), false, `Scenario executed twice: ${name}`);
      outcomes[name] = value;
      fs.writeFileSync('/work/results/scenarios.json', JSON.stringify(outcomes, null, 2) + '\n');
    }
    async function waitFor(check, description) {
      const deadline = Date.now() + 15000;
      while (Date.now() < deadline) {
        const result = await check();
        if (result) return result;
        await new Promise(resolve => setTimeout(resolve, 100));
      }
      throw new Error(`Timed out: ${description}`);
    }
    async function bundle() {
      const response = await fetch(url);
      const body = await response.text();
      return {status: response.status, body};
    }
    async function changed(name, filenames, mutate, token, missing = false) {
      const cursor = rows().length;
      mutate();
      await waitFor(() => {
        const trace = rows();
        return filenames.every(filename => trace.slice(cursor).some(row => {
          if (!row.received?.subscription) return false;
          const subscription = trace.findLast(request => request.command?.[0] === 'subscribe' &&
            request.command[2] === row.received.subscription && request.response?.subscribe);
          return row.received.files?.some(file =>
            path.posix.join(subscription?.command[3]?.relative_root ?? '', typeof file === 'string' ? file : file.name) === filename &&
            (!missing || file.exists === false));
        }));
      }, `${name} subscription delivery`);
      const reply = await waitFor(async () => {
        const reply = await bundle();
        if (!missing) return reply.status === 200 && reply.body.includes(token) && reply;
        if (![404, 500].includes(reply.status)) return false;
        const error = JSON.parse(reply.body);
        return error.type === 'UnableToResolveError' && error.targetModuleName === './extra' && reply;
      }, `${name} bundle result`);
      const result = missing ? {status: reply.status, missing: 'extra.js'} : {status: reply.status, token};
      if (name === 'daemon-recovery') result.application_restarted = recovering;
      scenario(name, result);
    }
    const initial = await bundle();
    assert.equal(initial.status, 200, initial.body);
    assert.match(initial.body, recovering ? /WATCHMAN_RECOVERED/ : /WATCHMAN_BEFORE/);
    assert.match(initial.body, recovering ? /WATCHMAN_SHARED_AFTER/ : /WATCHMAN_SHARED_BEFORE/);
    const capabilities = ['field-content.sha1hex', 'relative_root', 'suffix-set', 'wildmatch'];
    assert(rows().slice(startupCursor).some(row => ['version', 'list-capabilities'].includes(row.command?.[0]) &&
      !row.error && !row.response?.error && (row.exit_code ?? 0) === 0 &&
      capabilities.every(name => Array.isArray(row.response?.capabilities)
        ? row.response.capabilities.includes(name) : row.response?.capabilities?.[name] === true)),
    'Metro capability negotiation missing');
    assert(rows().slice(startupCursor).some(row => row.command?.[0] === 'watch-project' && row.command[1] === app &&
      row.response?.watch === root && row.response.relative_path === 'app'), 'Metro nested root did not consolidate');
    if (recovering) {
      assert(rows().slice(startupCursor).some(row => row.command?.[0] === 'subscribe' &&
        row.command[1] === root && row.command[3]?.relative_root === 'shared' &&
        row.response?.subscribe && !row.error), 'Restarted Metro did not resubscribe');
      await changed('daemon-recovery', ['shared/value.js'], () => {
        fs.writeFileSync(sharedValue, "module.exports = 'WATCHMAN_RECONNECTED';\n");
      }, 'WATCHMAN_RECONNECTED');
      return;
    }
    scenario('initial', {status: initial.status, token: 'WATCHMAN_BEFORE', relative_path: 'app'});
    await changed('atomic-save', ['app/value.js'], () => {
      fs.writeFileSync(value + '.new', "module.exports = 'WATCHMAN_AFTER';\n");
      fs.renameSync(value + '.new', value);
    }, 'WATCHMAN_AFTER');
    await changed('create', ['app/extra.js', 'app/index.js'], () => {
      fs.writeFileSync(extra, "module.exports = 'WATCHMAN_CREATED';\n");
      fs.writeFileSync(entry, "console.log(require('./extra'), require('../shared/value'));\n");
    }, 'WATCHMAN_CREATED');
    await changed('delete', ['app/extra.js'], () => fs.unlinkSync(extra), null, true);
    await changed('missing-import-recovery', ['app/extra.js'], () => {
      fs.writeFileSync(extra, "module.exports = 'WATCHMAN_RECOVERED';\n");
    }, 'WATCHMAN_RECOVERED');
    await changed('watch-folder', ['shared/value.js'], () => {
      fs.writeFileSync(sharedValue, "module.exports = 'WATCHMAN_SHARED_AFTER';\n");
    }, 'WATCHMAN_SHARED_AFTER');
    const cursor = rows().length;
    fs.writeFileSync('/work/restart.request', 'restart\n');
    await waitFor(() => fs.existsSync('/work/restart.ready'), 'daemon restart');
    await waitFor(() => rows().slice(cursor).some(row => row.command?.[0] === 'subscribe' &&
      row.command[1] === root && row.command[3]?.relative_root === 'shared' &&
      row.response?.subscribe && !row.error), 'Metro reconnect and resubscribe');
    await changed('daemon-recovery', ['shared/value.js'], () => {
      fs.writeFileSync(sharedValue, "module.exports = 'WATCHMAN_RECONNECTED';\n");
    }, 'WATCHMAN_RECONNECTED');
  } finally {
    await new Promise((resolve, reject) => httpServer.close(error => error ? reject(error) : resolve()));
  }
}

if (require.main === module) {
  metro(process.argv[2]).then(() => process.exit(0), error => {
    fs.writeFileSync('/work/results/metro-error.json', JSON.stringify({message: error.message, stack: error.stack}) + '\n');
    console.error(error);
    process.exit(1);
  });
}
