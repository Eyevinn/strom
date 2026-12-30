// Shared helpers for the browser tests (`*.pw.js`). Not a test file itself.
//
// The tests load the real pages from backend/static/ and answer every request the
// page makes through Playwright route interception, so there is no Strom server and
// no GStreamer. The page sees the origin below; nothing listens on it.
const fs = require('fs');
const path = require('path');

const ORIGIN = 'http://localhost:8080';

// STROM_STATIC_DIR points the tests at another copy of backend/static/. It exists to
// prove the tests guard the pages: run them against a copy with a fix reverted.
const STATIC_DIR = process.env.STROM_STATIC_DIR
    ? path.resolve(process.env.STROM_STATIC_DIR)
    : path.resolve(__dirname, '..');

// The routes of the Strom server that serve the pages and their assets
// (backend/src/lib.rs: player_router and static_router).
const PAGES = {
    '/player/whep': 'whep/player.html',
    '/player/whep-streams': 'whep/streams.html',
    '/player/whip-ingest': 'whip/ingest.html',
};
const ASSETS = {
    '/static/webrtc.css': ['webrtc/webrtc.css', 'text/css'],
    '/static/webrtc.js': ['webrtc/webrtc.js', 'application/javascript'],
    '/static/devices.js': ['webrtc/devices.js', 'application/javascript'],
    '/static/whep.css': ['whep/whep.css', 'text/css'],
    '/static/whep.js': ['whep/whep.js', 'application/javascript'],
    '/static/whip.css': ['whip/whip.css', 'text/css'],
    '/static/whip.js': ['whip/whip.js', 'application/javascript'],
};

function read(rel) {
    return fs.readFileSync(path.join(STATIC_DIR, rel), 'utf8');
}

/**
 * Serve the real pages and assets. `endpoint` fills the `{{ENDPOINT}}` placeholder the
 * server substitutes into player.html (backend/src/api/whep_player.rs).
 * `api(request, url)` handles everything else and returns a Playwright fulfill object,
 * or undefined for a 404.
 */
async function serve(context, { endpoint = '', api }) {
    const log = { requests: [] };
    await context.route(ORIGIN + '/**', async (route) => {
        const request = route.request();
        const url = new URL(request.url());
        log.requests.push(request.method() + ' ' + url.pathname);
        if (request.method() === 'GET' && PAGES[url.pathname]) {
            const html = read(PAGES[url.pathname]).replace('{{ENDPOINT}}', endpoint);
            return route.fulfill({ status: 200, contentType: 'text/html', body: html });
        }
        if (request.method() === 'GET' && ASSETS[url.pathname]) {
            const [file, type] = ASSETS[url.pathname];
            return route.fulfill({ status: 200, contentType: type, body: read(file) });
        }
        if (url.pathname === '/api/ice-servers') {
            // No STUN/TURN: both ends are in one browser.
            return route.fulfill({ json: { ice_servers: [], ice_transport_policy: 'all' } });
        }
        if (url.pathname === '/api/client-log') {
            return route.fulfill({ status: 204 });
        }
        if (url.pathname === '/assets/favicon.ico') {
            return route.fulfill({ status: 204 });
        }
        const handled = api && (await api(request, url));
        if (handled) return route.fulfill(handled);
        return route.fulfill({ status: 404, body: 'not mocked: ' + url.pathname });
    });
    return log;
}

/**
 * The server side of a WebRTC session: a second page in the same browser that answers
 * the offer the page under test POSTs. `tracks` says what it sends back (`{video: n,
 * audio: n}`, real senders: canvas capture and a WebAudio oscillator); with
 * `{video: 0, audio: 0}` it only receives, as a WHIP server does.
 */
async function openAnswerer(context, tracks) {
    const page = await context.newPage();
    // A page at the mocked origin, so the autoplay policy treats it like any other page.
    await context.route(ORIGIN + '/__answerer', (route) =>
        route.fulfill({
            contentType: 'text/html',
            body: '<!doctype html><button id="go">go</button>',
        }),
    );
    await page.goto(ORIGIN + '/__answerer');
    await page.evaluate((spec) => {
        window.__pcs = [];
        window.__audioCtx = new AudioContext();
        window.answer = async (offerSdp) => {
            const pc = new RTCPeerConnection({ iceServers: [] });
            window.__pcs.push(pc);
            await pc.setRemoteDescription({ type: 'offer', sdp: offerSdp });
            const stream = new MediaStream();
            for (let i = 0; i < spec.video; i++) {
                const canvas = document.createElement('canvas');
                canvas.width = 320;
                canvas.height = 180;
                const g = canvas.getContext('2d');
                let n = 0;
                setInterval(() => {
                    g.fillStyle = 'hsl(' + ((n * 7 + i * 120) % 360) + ',80%,50%)';
                    g.fillRect(0, 0, 320, 180);
                    n++;
                }, 33);
                stream.addTrack(canvas.captureStream(30).getVideoTracks()[0]);
            }
            for (let i = 0; i < spec.audio; i++) {
                const osc = window.__audioCtx.createOscillator();
                const dest = window.__audioCtx.createMediaStreamDestination();
                osc.frequency.value = 440 + i * 110;
                osc.connect(dest);
                osc.start();
                stream.addTrack(dest.stream.getAudioTracks()[0]);
            }
            // addTrack reuses the transceivers the offer created, in m-line order.
            for (const track of stream.getTracks()) pc.addTrack(track, stream);
            await pc.setLocalDescription(await pc.createAnswer());
            if (pc.iceGatheringState !== 'complete') {
                await new Promise((resolve) => {
                    pc.addEventListener('icegatheringstatechange', () => {
                        if (pc.iceGatheringState === 'complete') resolve();
                    });
                });
            }
            return pc.localDescription.sdp;
        };
        window.closeAll = () => window.__pcs.forEach((pc) => pc.close());
    }, tracks);
    // The oscillator only produces samples once its AudioContext runs, and the
    // autoplay policy wants a gesture for that.
    await page.click('#go');
    await page.evaluate(() => window.__audioCtx.resume());
    return page;
}

module.exports = { ORIGIN, ASSETS, serve, openAnswerer };
