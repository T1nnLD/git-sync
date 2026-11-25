'use strict';
let body = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', chunk => { body += chunk; if (body.length > 16384) process.exit(1); });
process.stdin.on('end', () => {
  try {
    const result = JSON.parse(body);
    const [slot, release] = process.argv.slice(2);
    if (result.ready !== true || result.slot !== slot || (release && result.release !== release)) process.exit(1);
  } catch { process.exit(1); }
});
