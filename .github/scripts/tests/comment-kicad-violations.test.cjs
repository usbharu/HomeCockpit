const assert = require('node:assert/strict');
const test = require('node:test');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const publish = require('../comment-kicad-violations.cjs');

const metadata = () => ({
  pr_number: 152,
  head_sha: 'b'.repeat(40),
  base_sha: 'a'.repeat(40),
  base_ref: 'master',
  head_repo: 'usbharu/HomeCockpit',
});
const SVG = '<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10" /></svg>\n';
const summary = () => '## KiCad ERC: button-panel-erc\n\nFound **1 error-level ERC violation(s)**.\n';

test('comment body keeps reports escaped and links the source run artifacts', () => {
  const body = publish.buildBody({
    summaries: [publish.sanitizeSummary('<script>x</script> @team\n' + summary())],
    imageLinks: ['![button-panel-erc](https://example/raw/sha/button-panel-erc.violations.svg)'],
    artifactLinks: ['- [button-panel-erc-reports](https://example/artifact/5)'],
    runUrl: 'https://example/actions/runs/10',
    runNumber: 2,
  });
  assert.match(body, /homecockpit-kicad-ci/);
  assert.doesNotMatch(body, /<script>/);
  assert.match(body, /&lt;script&gt;/);
  assert.doesNotMatch(body, /@team/);
  assert.match(body, /&#64;team/);
  assert.match(body, /button-panel-erc-reports/);
  assert.match(body, /CI run #2/);
});

test('comment body has a fallback when reports are missing and stays under the limit', () => {
  const body = publish.buildBody({
    summaries: [], imageLinks: [], artifactLinks: [], runUrl: 'https://run', runNumber: 1,
  });
  assert.match(body, /詳細レポートを取得できませんでした/);
  assert.match(body, /KiCad artifact は利用できません/);
  const large = publish.buildBody({
    summaries: ['x'.repeat(60000)], imageLinks: [], artifactLinks: [], runUrl: 'https://run', runNumber: 1,
  });
  assert.ok(large.length < 52000);
  assert.match(large, /詳細は artifact のレポートを確認してください/);
});

test('summaries and SVG images reject traversal, symlinks and script payloads', () => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'kicad-report-files-'));
  try {
    fs.writeFileSync(path.join(directory, 'button-panel-erc.summary.md'), summary());
    fs.writeFileSync(path.join(directory, 'button-panel-erc.violations.svg'), SVG);
    assert.equal(publish.readSummaries(directory).length, 1);
    assert.equal(publish.readImages(directory).length, 1);

    fs.writeFileSync(path.join(directory, 'Bad Name.summary.md'), summary());
    assert.throws(() => publish.readSummaries(directory), /Invalid summary file/);
    fs.rmSync(path.join(directory, 'Bad Name.summary.md'));

    fs.writeFileSync(path.join(directory, 'Bad Name.violations.svg'), SVG);
    assert.throws(() => publish.readImages(directory), /Invalid image file/);
    fs.rmSync(path.join(directory, 'Bad Name.violations.svg'));

    fs.writeFileSync(path.join(directory, 'button-panel-erc.violations.svg'), '<svg><script>alert(1)</script></svg>');
    assert.throws(() => publish.readImages(directory), /Invalid KiCad violation SVG/);

    fs.rmSync(path.join(directory, 'button-panel-erc.violations.svg'));
    fs.symlinkSync(path.join(directory, 'button-panel-erc.summary.md'),
      path.join(directory, 'button-panel-erc.violations.svg'));
    assert.throws(() => publish.readImages(directory), /Invalid report file/);
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

async function withMock({
  data = metadata(), comments = [], currentHead, headAfterUpload,
  branchExists = false, runOverrides = {}, prOverrides = {}, artifacts, jobs,
  prepareDirectory, expectedError,
} = {}, callback) {
  const expected = metadata();
  const current = currentHead ?? expected.head_sha;
  const afterUpload = headAfterUpload ?? current;
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kicad-violation-comment-'));
  const reportDirectory = path.join(root, 'reports');
  const metadataDirectory = path.join(root, 'metadata');
  fs.mkdirSync(reportDirectory);
  fs.mkdirSync(metadataDirectory);
  fs.writeFileSync(path.join(metadataDirectory, 'pr-metadata.json'), JSON.stringify(data));
  fs.writeFileSync(path.join(reportDirectory, 'button-panel-erc.summary.md'), summary());
  fs.writeFileSync(path.join(reportDirectory, 'button-panel-erc.violations.svg'), SVG);
  const artifactsList = artifacts || [
    { name: 'ci-pr-metadata', id: 4 }, { name: 'button-panel-erc-reports', id: 5 },
  ];
  const jobsList = jobs || [
    { name: 'KiCad button panel erc', conclusion: 'failure' },
    { name: 'KiCad main board erc', conclusion: 'success' },
    { name: 'IMCP tests', conclusion: 'success' },
  ];
  const calls = [];
  const method = (name, result = {}) => async (args) => {
    calls.push({ name, args });
    return { data: result };
  };
  let pullReads = 0;
  const github = {
    rest: {
      pulls: { get: async (args) => {
        calls.push({ name: 'pulls.get', args });
        pullReads += 1;
        return { data: {
          number: 152, state: 'open', base: { sha: expected.base_sha, ref: 'master' },
          head: {
            sha: pullReads === 1 ? current : afterUpload,
            repo: { full_name: 'usbharu/HomeCockpit' },
          },
          ...prOverrides,
        } };
      } },
      issues: {
        listComments: 'comments', updateComment: method('updateComment'), createComment: method('createComment'),
      },
      actions: { listWorkflowRunArtifacts: 'artifacts', listJobsForWorkflowRun: 'jobs' },
      git: {
        getRef: async (args) => {
          calls.push({ name: 'getRef', args });
          if (branchExists) return { data: { object: { sha: 'old-image-commit' } } };
          throw Object.assign(new Error('not found'), { status: 404 });
        },
        createBlob: method('createBlob', { sha: 'blob' }),
        createTree: method('createTree', { sha: 'tree' }),
        createCommit: method('createCommit', { sha: 'image-commit' }),
        createRef: method('createRef'),
        updateRef: method('updateRef'),
      },
    },
    paginate: async (endpoint, args) => {
      if (args.run_id !== undefined) assert.equal(args.run_id, 10);
      if (endpoint === 'artifacts') return artifactsList;
      if (endpoint === 'jobs') return jobsList;
      return comments;
    },
  };
  const context = {
    repo: { owner: 'usbharu', repo: 'HomeCockpit' },
    payload: { workflow_run: {
      id: 10, run_number: 2, event: 'pull_request', path: '.github/workflows/ci.yml',
      head_sha: expected.head_sha, conclusion: 'failure',
      head_repository: { full_name: 'usbharu/HomeCockpit' },
      pull_requests: [{ number: 152, head: { sha: expected.head_sha }, base: { ref: 'master' } }],
      ...runOverrides,
    } },
    serverUrl: 'https://github.com', runId: 99, runNumber: 77,
  };
  try {
    if (prepareDirectory) prepareDirectory({ root, reportDirectory, metadataDirectory });
    const action = () => publish({
      github, context, core: { info() {} }, reportDirectory, metadataDirectory,
    });
    if (expectedError) await assert.rejects(action, expectedError);
    else await action();
    await callback(calls);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test('publish uploads validated SVG images to the artifact branch and creates a comment', async () => {
  await withMock({}, (calls) => {
    assert.equal(calls.find((c) => c.name === 'createRef').args.ref, 'refs/heads/ci-artifacts/pr-152');
    assert.equal(calls.find((c) => c.name === 'createCommit').args.parents[0], 'a'.repeat(40));
    const comment = calls.find((c) => c.name === 'createComment');
    assert.match(comment.args.body, /raw\/image-commit\/button-panel-erc\.violations\.svg/);
    assert.match(comment.args.body, /actions\/runs\/10\/artifacts\/5/);
    assert.match(comment.args.body, /homecockpit-kicad-ci/);
  });
});

test('rerun updates the existing comment and image branch', async () => {
  await withMock({
    branchExists: true,
    comments: [{ id: 7, user: { login: 'github-actions[bot]' }, body: '<!-- homecockpit-kicad-ci -->' }],
  }, (calls) => {
    assert.equal(calls.find((c) => c.name === 'updateComment').args.comment_id, 7);
    assert.equal(calls.find((c) => c.name === 'updateRef').args.ref, 'heads/ci-artifacts/pr-152');
    assert.equal(calls.find((c) => c.name === 'updateRef').args.force, true);
    assert.ok(!calls.find((c) => c.name === 'createComment'));
  });
});

test('prepare skips unrelated, forked, cancelled and non-failing KiCad runs', async () => {
  for (const runOverrides of [
    { head_repository: { full_name: 'someone/fork' } },
    { event: 'push' }, { path: '.github/workflows/unrelated.yml' }, { conclusion: 'cancelled' },
    { pull_requests: [] },
  ]) {
    await withMock({ runOverrides }, (calls) => assert.deepEqual(calls, []));
  }
  for (const options of [
    { prOverrides: { state: 'closed' } },
    { prOverrides: { base: { ref: 'other-branch' } } },
    { prOverrides: { head: { sha: metadata().head_sha, repo: { full_name: 'someone/fork' } } } },
    { artifacts: [{ name: 'button-panel-erc-reports', id: 5 }] },
    { jobs: [{ name: 'KiCad button panel erc', conclusion: 'success' }] },
  ]) {
    await withMock(options, (calls) => {
      assert.ok(!calls.find((c) => c.name === 'createComment' || c.name === 'updateComment'));
    });
  }
});

test('PR changed during image upload does not receive a stale comment', async () => {
  await withMock({ headAfterUpload: 'c'.repeat(40) }, (calls) => {
    assert.ok(calls.find((c) => c.name === 'createBlob'));
    assert.ok(!calls.find((c) => c.name === 'createComment' || c.name === 'updateComment'));
  });
});

test('artifact cannot forge PR metadata or comment on a different PR', async () => {
  for (const mutate of [
    (data) => { data.pr_number = 999; },
    (data) => { data.head_sha = 'c'.repeat(40); },
    (data) => { data.base_sha = 'c'.repeat(40); },
    (data) => { data.base_ref = 'other'; },
    (data) => { data.head_repo = 'someone/fork'; },
    (data) => { data.pr_number = '152'; },
  ]) {
    const data = metadata();
    mutate(data);
    await withMock({ data, expectedError: /PR metadata does not match/ }, (calls) => {
      assert.ok(!calls.find((c) => c.name === 'createBlob' || c.name === 'createComment'));
    });
  }
});

test('invalid reports fail before any write API call', async () => {
  await withMock({
    prepareDirectory({ reportDirectory }) {
      fs.writeFileSync(path.join(reportDirectory, 'button-panel-erc.violations.svg'),
        '<svg><script>alert(1)</script></svg>');
    },
    expectedError: /Invalid KiCad violation SVG/,
  }, (calls) => {
    assert.ok(!calls.find((c) => c.name === 'createBlob' || c.name === 'createComment'));
  });
});

test('privileged comment workflow executes only default-branch code from workflow_run', () => {
  const workflows = path.resolve(__dirname, '../../workflows');
  const ci = fs.readFileSync(path.join(workflows, 'ci.yml'), 'utf8');
  const comment = fs.readFileSync(path.join(workflows, 'kicad-violation-comment.yml'), 'utf8');
  const cleanup = fs.readFileSync(path.join(workflows, 'cleanup-ci-branches.yml'), 'utf8');
  assert.doesNotMatch(ci, /\n  kicad-pr-comment:/);
  assert.doesNotMatch(ci, /\n\s+contents: write/);
  assert.match(ci, /actions\/upload-artifact@v7[\s\S]*?name: ci-pr-metadata/);
  assert.match(comment, /workflow_run:\s*\n\s*workflows: \[CI\]/);
  assert.match(comment, /    permissions:\n(?:      .*\n)*      pull-requests: write\n/);
  assert.match(comment, /ref: \$\{\{ github\.sha \}\}\s*\n\s*path: trusted/);
  assert.match(comment, /require\('\.\/trusted\/\.github\/scripts\/comment-kicad-violations\.cjs'\)/);
  assert.match(comment, /path: \$\{\{ runner\.temp \}\}\/kicad-reports/);
  assert.match(comment, /path: \$\{\{ runner\.temp \}\}\/kicad-metadata/);
  assert.match(comment, /run-id: \$\{\{ github\.event\.workflow_run\.id \}\}/);
  assert.match(cleanup, /pull_request:\s*\n\s*types: \[closed\]/);
  assert.match(cleanup, /    if: github\.event\.pull_request\.head\.repo\.full_name == github\.repository\n/);
  for (const branch of ['ci-artifacts/pr-', 'ci-previews/pr-', 'ci-solidcraft-previews/pr-']) {
    assert.match(cleanup, new RegExp(branch));
  }
  assert.match(cleanup, /permissions:\n\s+contents: write/);
});

test('prepare includes hub board ERC/DRC artifacts and failing hub board jobs', async () => {
  await withMock({
    prepareDirectory({ reportDirectory }) {
      fs.writeFileSync(path.join(reportDirectory, 'hub-board-drc.summary.md'),
        '## KiCad DRC: hub-board-drc\n\nFound **1 error-level DRC violation(s)**.\n');
      fs.writeFileSync(path.join(reportDirectory, 'hub-board-drc.violations.svg'), SVG);
    },
    artifacts: [
      { name: 'ci-pr-metadata', id: 4 },
      { name: 'hub-board-erc-reports', id: 6 },
      { name: 'hub-board-drc-reports', id: 7 },
    ],
    jobs: [
      { name: 'KiCad hub board erc', conclusion: 'success' },
      { name: 'KiCad hub board drc', conclusion: 'failure' },
    ],
  }, (calls) => {
    const comment = calls.find((c) => c.name === 'createComment');
    assert.ok(comment);
    assert.match(comment.args.body, /hub-board-erc-reports/);
    assert.match(comment.args.body, /hub-board-drc-reports/);
    assert.match(comment.args.body, /raw\/image-commit\/hub-board-drc\.violations\.svg/);
  });
});
