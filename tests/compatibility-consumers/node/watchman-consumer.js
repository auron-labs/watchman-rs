'use strict';

const watchman = require('fb-watchman');
const packageVersion = require('fb-watchman/package.json').version;

if (process.argv.length !== 4) {
  throw new Error('usage: watchman-consumer.js SOCKET ROOT');
}
if (packageVersion !== '2.0.2') {
  throw new Error(`expected fb-watchman 2.0.2, found ${packageVersion}`);
}

process.env.WATCHMAN_SOCK = process.argv[2];
const client = new watchman.Client();

function command(request) {
  return new Promise((resolve, reject) => {
    client.command(request, (error, response) => error ? reject(error) : resolve(response));
  });
}

(async () => {
  const version = await command(['version']);
  const watch = await command(['watch-project', process.argv[3]]);
  const query = await command(['query', watch.watch, {
    fields: ['name'], expression: ['name', 'consumer.txt', 'wholename'],
  }]);
  client.end();
  if (typeof version.version !== 'string' || !version.version ||
      !Array.isArray(query.files) || query.files.length !== 1 ||
      query.files[0] !== 'consumer.txt' || query.is_fresh_instance !== true) {
    throw new Error('unexpected Watchman response');
  }
  console.log('independent Node Watchman client passed');
})().catch((error) => {
  client.end();
  throw error;
});
