// Unit tests for the click areas the Replay page lays over the multiview.
//
// The page script is inline in replay.html and DOM-driven, so it cannot be
// require()d. The part from the mixer state poll to the click areas is cut out
// of the page and evaluated against stubs, so the test runs the code the page
// ships rather than a copy.

const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const html = fs.readFileSync(path.join(__dirname, '..', 'replay.html'), 'utf8');

function between(from, to) {
    const start = html.indexOf(from);
    const end = html.indexOf(to, start);
    assert.ok(start !== -1 && end !== -1, `replay.html no longer has ${from} ... ${to}`);
    return html.slice(start, end);
}

const source = between('let mixerKey', "$('mvVid').addEventListener('resize', layoutHits)");

// A 1280x720 multiview shown at its own size, with 3 inputs.
function page(mvFill) {
    const video = { videoWidth: 1280, videoHeight: 720, clientWidth: 1280, clientHeight: 720 };
    const box = { innerHTML: '' };
    const sandbox = {
        ctx: { vm: 'mix', mvFill, numInputs: 3, numPips: 0, labels: ['A', 'B', 'C'] },
        mixer: {},
        state: {},
        FLOW: 'f',
        $: id => (id === 'mvVid' ? video : box),
        api: async () => sandbox.state,
        esc: s => s,
        renderAngles: () => {},
        setInterval: () => {},
    };
    vm.runInNewContext(source + '\nthis.layoutHits = layoutHits; this.refreshMixer = refreshMixer;', sandbox);
    const sizes = () => [...box.innerHTML.matchAll(/width:([\d.]+)px;height:([\d.]+)px/g)]
        .map(m => [Math.round(+m[1]), Math.floor(+m[2])]);
    return { sandbox, box, sizes };
}

const grid = { rows: 1, columns: 3, inputs: 3, pips: 0 };

test('a fill multiview has no click areas while the grid is missing', async () => {
    const p = page(true);
    p.sandbox.layoutHits(); // the video's loadedmetadata, before any state
    assert.equal(p.sizes().length, 0);
    await p.sandbox.refreshMixer(); // a state without a grid
    assert.equal(p.sizes().length, 0);
});

test('a grid that arrives after the video metadata draws the fill click areas', async () => {
    const p = page(true);
    p.sandbox.layoutHits();
    p.sandbox.state = { multiview_grid: grid };
    await p.sandbox.refreshMixer(); // no resize event follows
    assert.equal(p.sizes().length, 3);
    for (const [w] of p.sizes()) assert.equal(w, 418);
});

test('an unchanged grid does not redraw the click areas on every poll', async () => {
    const p = page(true);
    p.sandbox.state = { multiview_grid: grid };
    await p.sandbox.refreshMixer();
    p.box.innerHTML = 'untouched';
    await p.sandbox.refreshMixer();
    assert.equal(p.box.innerHTML, 'untouched');
});

test('a standard multiview does not wait for the grid', () => {
    const p = page(false);
    p.sandbox.layoutHits();
    assert.equal(p.sizes().length, 3);
    for (const [w] of p.sizes()) assert.ok(w < 418);
});
