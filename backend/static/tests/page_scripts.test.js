// Guards the <script> tags of the served pages. whep.js and whip.js are classic
// scripts that call globals from webrtc.js, so a page that loads one of them must
// load webrtc.js before it. The Replay page did not, and showed "Video unavailable
// (resolveResourceUrl is not defined)" (#2035).

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { ASSETS } = require('./pw_helpers.js');

const STATIC = path.join(__dirname, '..');

// The `src` of every script tag of a page, in page order.
function scriptSources(page) {
    const html = fs.readFileSync(path.join(STATIC, page), 'utf8').replace(/<!--[\s\S]*?-->/g, '');
    return [...html.matchAll(/<script\b[^>]*?\ssrc\s*=\s*["']([^"']+)["']/g)].map((m) => m[1]);
}

test('the Replay page scripts complete a WHEP connect', async () => {
    const errors = [];
    const context = vm.createContext({
        console: { log() {}, error() {} },
        URL,
        crypto: globalThis.crypto,
        location: { href: 'https://strom.example.com/player/replay/flow/group' },
        fetch: async (url, opts = {}) => {
            if (url === '/api/ice-servers') return { ok: true, json: async () => ({}) };
            if (opts.method === 'POST') {
                return {
                    ok: true,
                    headers: { get: (name) => (name === 'Location' ? '/whep/program/resource/abc' : null) },
                    text: async () => 'v=0\r\n',
                };
            }
            return { ok: true, text: async () => '' };
        },
        RTCPeerConnection: class {
            constructor() {
                this.iceConnectionState = 'new';
                this.iceGatheringState = 'complete';
                this.connectionState = 'new';
                this.signalingState = 'stable';
                this.localDescription = null;
            }
            addTransceiver() { return {}; }
            async createOffer() { return { type: 'offer', sdp: 'v=0\r\n' }; }
            async setLocalDescription(desc) { this.localDescription = desc; }
            async setRemoteDescription() {}
            async getStats() { return new Map(); }
            close() {}
        },
        setTimeout,
        clearTimeout,
        setInterval,
        clearInterval,
    });
    for (const src of scriptSources('replay.html')) {
        assert.ok(ASSETS[src], `replay.html loads ${src}, which ASSETS in pw_helpers.js does not map`);
        vm.runInContext(fs.readFileSync(path.join(STATIC, ASSETS[src][0]), 'utf8'), context);
    }
    const WhepConnection = vm.runInContext('WhepConnection', context);

    const conn = new WhepConnection('/whep/program', { onError: (e) => errors.push(String(e)) });
    const ok = await conn.connect();

    assert.deepEqual(errors, []);
    assert.equal(ok, true);
    assert.equal(conn.resourceUrl, 'https://strom.example.com/whep/program/resource/abc');
    conn.disconnect();
});

test('every page that loads whep.js or whip.js loads webrtc.js first', () => {
    const pages = fs
        .readdirSync(STATIC, { recursive: true })
        .map((p) => p.split(path.sep).join('/'))
        .filter((p) => p.endsWith('.html') && !/(^|\/)(tests|node_modules)\//.test(p));
    const checked = [];
    const broken = [];
    for (const page of pages) {
        const sources = scriptSources(page);
        const first = sources.findIndex((s) => s === '/static/whep.js' || s === '/static/whip.js');
        if (first === -1) continue;
        checked.push(page);
        const webrtc = sources.indexOf('/static/webrtc.js');
        if (webrtc === -1 || webrtc > first) broken.push(page);
    }
    assert.ok(checked.length >= 5, `expected at least 5 pages with whep.js or whip.js, found ${checked}`);
    assert.deepEqual(broken, []);
});
