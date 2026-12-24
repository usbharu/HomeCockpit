const fs = require('node:fs');
const path = require('node:path');

const MARKER = '<!-- homecockpit-kicad-ci -->';
const REPORT_ARTIFACT = /^(?:button-panel-erc|button-panel-drc|main-board-erc|hub-board-erc|hub-board-drc)-reports$/;
const SUMMARY_NAME = /^[a-z0-9-]+\.summary\.md$/;
const IMAGE_NAME = /^[a-z0-9-]+\.violations\.svg$/;
const MAX_SUMMARY_BYTES = 512 * 1024;
const MAX_SUMMARY_FILES = 20;
const MAX_IMAGE_BYTES = 5 * 1024 * 1024;
const MAX_IMAGE_TOTAL_BYTES = 20 * 1024 * 1024;
const MAX_IMAGE_FILES = 20;

async function prepare({ github, context, core }) {
  const run = context.payload.workflow_run;
  const repository = `${context.repo.owner}/${context.repo.repo}`;
  if (!run || run.event !== 'pull_request' || run.path !== '.github/workflows/ci.yml'
      || run.head_repository?.full_name !== repository
      || !['success', 'failure'].includes(run.conclusion)) {
    core.info('Skipping an unsupported CI source run');
    return null;
  }
  // Only GitHub's run metadata identifies the PR. Never accept a number from the artifact.
  const candidate = run.pull_requests?.find((pr) => pr.head.sha === run.head_sha && pr.base.ref === 'master');
  if (!candidate) {
    core.info('No matching PR in the source run metadata');
    return null;
  }
  const { data: pr } = await github.rest.pulls.get({ ...context.repo, pull_number: candidate.number });
  if (pr.state !== 'open' || pr.base.ref !== 'master' || pr.head.repo?.full_name !== repository
      || pr.head.sha !== run.head_sha) {
    core.info('Skipping KiCad comments for a closed, forked or outdated PR');
    return null;
  }
  const artifacts = await github.paginate(github.rest.actions.listWorkflowRunArtifacts, {
    ...context.repo, run_id: run.id, per_page: 100,
  });
  const metadataArtifact = artifacts.find((item) => item.name === 'ci-pr-metadata' && !item.expired);
  if (!metadataArtifact) {
    core.info('The source run did not upload PR metadata');
    return null;
  }
  const reportArtifacts = artifacts
    .filter((item) => REPORT_ARTIFACT.test(item.name) && !item.expired)
    .sort((a, b) => a.name.localeCompare(b.name));
  const jobs = await github.paginate(github.rest.actions.listJobsForWorkflowRun, {
    ...context.repo, run_id: run.id, per_page: 100,
  });
  const kicadJobs = jobs.filter((job) => /^KiCad (?:button panel|main board|hub board)\b/.test(job.name));
  const shouldComment = kicadJobs.some((job) =>
    ['failure', 'timed_out', 'cancelled'].includes(job.conclusion));
  return { run, pr, metadataArtifact, reportArtifacts, shouldComment };
}

function readData(file, limit) {
  const stat = fs.lstatSync(file);
  if (!stat.isFile() || stat.size > limit) throw new Error(`Invalid report file: ${path.basename(file)}`);
  return fs.readFileSync(file);
}

function findFiles(directory, suffix) {
  if (!directory || !fs.existsSync(directory)) return [];
  const files = [];
  const walk = (current) => {
    for (const entry of fs.readdirSync(current, { withFileTypes: true })) {
      const entryPath = path.join(current, entry.name);
      if (entry.isSymbolicLink()) throw new Error(`Invalid report file: ${entry.name}`);
      if (entry.isDirectory()) walk(entryPath);
      else if (entry.isFile() && entry.name.endsWith(suffix)) files.push(entryPath);
    }
  };
  walk(directory);
  return files.sort();
}

function validateMetadata(metadata, { run, pr, repository }) {
  if (!metadata || typeof metadata !== 'object' || Array.isArray(metadata)
      || !Number.isSafeInteger(metadata.pr_number) || metadata.pr_number !== pr.number
      || typeof metadata.head_sha !== 'string' || metadata.head_sha !== run.head_sha
      || typeof metadata.base_sha !== 'string' || metadata.base_sha !== pr.base.sha
      || typeof metadata.base_ref !== 'string' || metadata.base_ref !== 'master'
      || metadata.base_ref !== pr.base.ref
      || typeof metadata.head_repo !== 'string'
      || metadata.head_repo.toLowerCase() !== repository.toLowerCase()) {
    throw new Error('PR metadata does not match the source run');
  }
}

function sanitizeSummary(text) {
  // Escaping raw HTML and mentions keeps untrusted report text inert in the PR comment.
  return String(text).trim().replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/@/g, '&#64;');
}

function readSummaries(directory) {
  const files = findFiles(directory, '.summary.md');
  if (files.length > MAX_SUMMARY_FILES) throw new Error('Too many KiCad summary files');
  return files
    .map((file) => {
      const name = path.basename(file);
      if (!SUMMARY_NAME.test(name)) throw new Error(`Invalid summary file: ${name}`);
      return sanitizeSummary(readData(file, MAX_SUMMARY_BYTES).toString('utf8'));
    })
    .filter(Boolean);
}

function readImages(directory) {
  const files = findFiles(directory, '.violations.svg');
  if (files.length > MAX_IMAGE_FILES) throw new Error('Too many KiCad images');
  let totalBytes = 0;
  return files.map((file) => {
    const name = path.basename(file);
    if (!IMAGE_NAME.test(name)) throw new Error(`Invalid image file: ${name}`);
    const content = readData(file, MAX_IMAGE_BYTES);
    totalBytes += content.length;
    if (totalBytes > MAX_IMAGE_TOTAL_BYTES) throw new Error('Oversized KiCad image payload');
    const text = content.toString('utf8');
    if (!/<svg\b/i.test(text) || /<script\b/i.test(text) || /<[^>]+\son[a-z]+\s*=/i.test(text)) {
      throw new Error('Invalid KiCad violation SVG');
    }
    return { name, content };
  });
}

function buildBody({ summaries, imageLinks, artifactLinks, runUrl, runNumber }) {
  let details = summaries.join('\n\n---\n\n');
  if (!details) {
    details = 'KiCad の詳細レポートを取得できませんでした。Actions の実行ログを確認してください。';
  }
  const maxDetailsLength = 48000;
  if (details.length > maxDetailsLength) {
    details = `${details.slice(0, maxDetailsLength)}\n\n…詳細は artifact のレポートを確認してください。`;
  }
  const reports = artifactLinks.length
    ? artifactLinks
    : ['- KiCad artifact は利用できません。'];
  return [
    MARKER,
    '## ❌ KiCad ERC/DRC check failed',
    '',
    'error-level の ERC/DRC 違反を検出しました。番号付きマーカー付きの基板・回路図 SVG と詳細レポートを artifact に保存しています。',
    '',
    `- [Actions の実行結果を開く](${runUrl})`,
    imageLinks.length > 0 ? '### Annotated images' : '',
    ...imageLinks,
    '',
    '- Reports / annotated images:',
    ...reports,
    '',
    details,
    '',
    `_このコメントは CI run #${runNumber} が自動更新しています。_`,
  ].join('\n');
}

async function publish({ github, context, core, reportDirectory, metadataDirectory }) {
  const source = await prepare({ github, context, core });
  if (!source || !source.shouldComment) return;
  const { run, pr, reportArtifacts } = source;
  const repo = context.repo;
  const repository = `${repo.owner}/${repo.repo}`;
  const metadata = JSON.parse(
    readData(path.join(metadataDirectory, 'pr-metadata.json'), 64 * 1024).toString('utf8'),
  );
  validateMetadata(metadata, { run, pr, repository });
  const summaries = readSummaries(reportDirectory);
  const images = readImages(reportDirectory);

  const rootUrl = `${context.serverUrl}/${repository}`;
  const runUrl = `${rootUrl}/actions/runs/${run.id}`;
  const artifactLinks = reportArtifacts.map((artifact) =>
    `- [${artifact.name}](${runUrl}/artifacts/${artifact.id})`);

  let imageCommit;
  if (images.length) {
    const branch = `ci-artifacts/pr-${pr.number}`;
    let parent;
    try {
      parent = (await github.rest.git.getRef({ ...repo, ref: `heads/${branch}` })).data.object.sha;
    } catch (error) {
      if (error.status !== 404) throw error;
    }
    const tree = [];
    for (const { name, content } of images) {
      const blob = await github.rest.git.createBlob({
        ...repo, content: content.toString('base64'), encoding: 'base64',
      });
      tree.push({ path: name, mode: '100644', type: 'blob', sha: blob.data.sha });
    }
    const createdTree = await github.rest.git.createTree({ ...repo, tree });
    const commit = await github.rest.git.createCommit({
      ...repo,
      message: `ci: update KiCad images for PR #${pr.number}`,
      tree: createdTree.data.sha,
      parents: [parent || pr.base.sha],
    });
    imageCommit = commit.data.sha;
    if (parent) {
      await github.rest.git.updateRef({ ...repo, ref: `heads/${branch}`, sha: imageCommit, force: true });
    } else {
      await github.rest.git.createRef({ ...repo, ref: `refs/heads/${branch}`, sha: imageCommit });
    }
  }
  const imageLinks = imageCommit
    ? images.map(({ name }) => {
      const label = name.replace(/\.violations\.svg$/, '');
      return `![${label}](${rootUrl}/raw/${imageCommit}/${encodeURIComponent(name)})`;
    })
    : [];
  const body = buildBody({
    summaries, imageLinks, artifactLinks, runUrl, runNumber: run.run_number,
  });

  const latest = await github.rest.pulls.get({ ...repo, pull_number: pr.number });
  if (latest.data.state !== 'open' || latest.data.base.ref !== 'master'
      || latest.data.head.sha !== run.head_sha) {
    core.info('Skipping a PR that changed while KiCad reports were being processed');
    return;
  }
  const comments = await github.paginate(github.rest.issues.listComments, {
    ...repo, issue_number: pr.number, per_page: 100,
  });
  const existing = comments.find((comment) =>
    comment.user?.login === 'github-actions[bot]' && comment.body?.includes(MARKER));
  if (existing) {
    await github.rest.issues.updateComment({ ...repo, comment_id: existing.id, body });
    core.info(`Updated KiCad PR comment ${existing.id}`);
  } else {
    await github.rest.issues.createComment({ ...repo, issue_number: pr.number, body });
    core.info('Created KiCad PR comment');
  }
}

module.exports = publish;
module.exports.prepare = prepare;
module.exports.buildBody = buildBody;
module.exports.validateMetadata = validateMetadata;
module.exports.sanitizeSummary = sanitizeSummary;
module.exports.readSummaries = readSummaries;
module.exports.readImages = readImages;
