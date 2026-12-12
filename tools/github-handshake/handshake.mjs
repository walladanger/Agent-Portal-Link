// Pure validation only. Caller must obtain immutable numeric author ID from
// GitHub's authenticated REST API and normalize the issue state to uppercase.
export function evaluateHandshake(policy, repo, issue) {
  if (typeof repo !== 'string' || !repo || repo !== policy?.repo ||
      !Array.isArray(policy.authorIds) || !Number.isSafeInteger(issue?.author?.id) ||
      issue.author.id <= 0 || !policy.authorIds.includes(issue.author.id) ||
      issue.state !== 'OPEN' || !Number.isSafeInteger(issue.number) || issue.number <= 0 ||
      issue.body !== 'PING' || !Array.isArray(issue.labels) ||
      !issue.labels.some(label => label?.name === 'agent-handshake') ||
      issue.labels.some(label => label?.name === 'agent-cancelled') ||
      typeof issue.title !== 'string' || issue.title.length !== 32) return null;
  const match = /^agent-handshake:([0-9a-f]{16})$/.exec(issue.title);
  if (!match) return null;
  return { id: match[1], receipt: `PONG ${match[1]}` };
}
