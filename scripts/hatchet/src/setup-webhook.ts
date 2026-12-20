import { execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import {
  V1WebhookHMACAlgorithm,
  V1WebhookHMACEncoding,
  V1WebhookSourceName,
} from '@hatchet-dev/typescript-sdk/clients/rest/generated/data-contracts.js';
import { hatchet, REPO, EVENT } from './hatchet.ts';

const name = 'alphatheta-connect-github-push';
const url = `${hatchet.config.api_url}/api/v1/stable/tenants/${hatchet.tenantId}/webhooks/${name}`;
const path = `repos/${REPO}/hooks`;
const eventKeyExpression = `headers['x-github-event'] == 'push' && input.ref == 'refs/heads/main' ? '${EVENT}' : 'alphatheta-connect:ignored'`;
type Hook = { id: number; active: boolean; events: string[]; config: { url: string } };

async function setup() {
  const args = process.argv.slice(2);
  if (args.length && args.join(' ') !== '--check') throw new Error('Invalid arguments');
  const hooks: Hook[] = JSON.parse(execFileSync('gh', ['api', path + '?per_page=100'], { encoding: 'utf8' }));
  const current = hooks.find(h => h.config.url === url);
  const list = await hatchet.webhooks.list({ webhookNames: [name] });
  const receiver = list.rows?.find(w => w.name === name);
  if (current || receiver) {
    if (current?.active && current.events.includes('push') && receiver?.authType === 'HMAC'
        && receiver.eventKeyExpression === eventKeyExpression) {
      console.log(`Already configured GitHub hook ${current.id} and Hatchet receiver ${name}`);
      return;
    }
    console.error('Incomplete or different webhook configuration. Inspect both ends before changing it.');
    process.exit(1);
  }
  if (args.includes('--check')) {
    console.log(`Ready to connect ${REPO} to ${name}. No webhook installed.`);
    return;
  }

  const secret = randomBytes(32).toString('hex');
  await hatchet.webhooks.create({
    name, sourceName: V1WebhookSourceName.GITHUB, eventKeyExpression,
    auth: {
      algorithm: V1WebhookHMACAlgorithm.SHA256,
      encoding: V1WebhookHMACEncoding.HEX,
      signatureHeaderName: 'X-Hub-Signature-256',
      signingSecret: secret,
    },
  });
  const body = {
    name: 'web', active: true, events: ['push'],
    config: { url, content_type: 'json', secret, insecure_ssl: '0' },
  };
  const hook: Hook = JSON.parse(execFileSync('gh', ['api', path, '--method', 'POST', '--input', '-'], {
    input: JSON.stringify(body), encoding: 'utf8', stdio: ['pipe', 'pipe', 'pipe'],
  }));
  console.log(`Connected GitHub hook ${hook.id} to Hatchet receiver ${name}`);
}

// SDK errors can include the request body, including the signing secret.
setup().then(() => process.exit(0), () => {
  console.error(`Webhook setup failed. Check GitHub hooks on ${REPO} and Hatchet receiver ${name}.`);
  process.exit(1);
});
