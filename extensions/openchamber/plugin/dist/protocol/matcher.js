/**
 * Portable evaluator for the agent's compiled exclude AST.
 *
 * The agent is the only compiler of exclude patterns. This module is a direct port of
 * `matches_with_ancestors` / `match_segments` / `glob_match` from `agent/src/model.rs`; it never
 * parses a pattern and never uses a regular expression. The controller applies exactly the tree
 * the agent returned from `policy.compile`.
 */
import crypto from 'node:crypto';
import { AgentError } from './errors.js';
export const MATCHER_VERSION = 1;
function pathParts(path) {
    return path.split('/').filter((segment) => segment.length > 0);
}
/** Rust `glob_match`: `*` and `?` over Unicode scalar values, no character classes. */
function globMatch(glob, text) {
    const globChars = Array.from(glob);
    const textChars = Array.from(text);
    const walk = (globIndex, textIndex) => {
        if (globIndex === globChars.length)
            return textIndex === textChars.length;
        const expected = globChars[globIndex];
        if (expected === '*') {
            for (let take = 0; textIndex + take <= textChars.length; take += 1) {
                if (walk(globIndex + 1, textIndex + take))
                    return true;
            }
            return false;
        }
        if (expected === '?') {
            return textIndex < textChars.length && walk(globIndex + 1, textIndex + 1);
        }
        return textIndex < textChars.length
            && textChars[textIndex] === expected
            && walk(globIndex + 1, textIndex + 1);
    };
    return walk(0, 0);
}
/** Rust `match_segments`: `any-depth` consumes zero or more path segments. */
function matchSegments(segments, segmentIndex, parts, partIndex) {
    if (segmentIndex === segments.length)
        return partIndex === parts.length;
    const segment = segments[segmentIndex];
    if (segment.kind === 'any-depth') {
        for (let take = 0; partIndex + take <= parts.length; take += 1) {
            if (matchSegments(segments, segmentIndex + 1, parts, partIndex + take))
                return true;
        }
        return false;
    }
    return partIndex < parts.length
        && globMatch(segment.glob, parts[partIndex])
        && matchSegments(segments, segmentIndex + 1, parts, partIndex + 1);
}
function patternMatches(pattern, path, isDir) {
    if (pattern.dirOnly && !isDir)
        return false;
    const parts = pathParts(path);
    if (pattern.anchored) {
        return matchSegments(pattern.segments, 0, parts, 0);
    }
    if (pattern.hasSlash || pattern.segments.some((segment) => segment.kind === 'any-depth')) {
        for (let start = 0; start < parts.length; start += 1) {
            if (matchSegments(pattern.segments, 0, parts, start))
                return true;
        }
        return false;
    }
    const last = parts[parts.length - 1];
    return last !== undefined && matchSegments(pattern.segments, 0, [last], 0);
}
/**
 * Rust `matches_with_ancestors`: a match on any directory prefix excludes everything below it.
 * The path is split and empty segments are dropped, so `""` matches nothing.
 */
export function matchesWithAncestors(patterns, path, isDir) {
    const parts = pathParts(path);
    for (let end = 1; end <= parts.length; end += 1) {
        const prefix = parts.slice(0, end).join('/');
        const prefixIsDir = end < parts.length || isDir;
        if (patterns.some((pattern) => patternMatches(pattern, prefix, prefixIsDir)))
            return true;
    }
    return false;
}
function invalidAst() {
    return new AgentError('INVALID_REQUEST', 'agent returned an invalid matcher AST');
}
function isSegment(value) {
    if (typeof value !== 'object' || value === null)
        return false;
    const record = value;
    if (record.kind === 'any-depth')
        return true;
    return record.kind === 'glob' && typeof record.glob === 'string';
}
function isPattern(value) {
    if (typeof value !== 'object' || value === null)
        return false;
    const record = value;
    return typeof record.anchored === 'boolean'
        && typeof record.dirOnly === 'boolean'
        && typeof record.hasSlash === 'boolean'
        && Array.isArray(record.segments)
        && record.segments.every(isSegment);
}
/** Validate the agent's envelope before trusting it. */
export function parseMatcherAst(value) {
    if (typeof value !== 'object' || value === null)
        throw invalidAst();
    const record = value;
    if (record.version !== MATCHER_VERSION
        || !Array.isArray(record.patterns)
        || !record.patterns.every(isPattern)) {
        throw invalidAst();
    }
    return { version: record.version, patterns: record.patterns };
}
/** Build the controller-side matcher from the agent's AST. */
export function compileMatcherAst(ast) {
    const parsed = parseMatcherAst(ast);
    return {
        matches(relPath, isDir) {
            return matchesWithAncestors(parsed.patterns, relPath, isDir);
        },
    };
}
/**
 * Canonical JSON of the matcher envelope, mirroring the Serde field order documented in
 * `protocol/SPEC.md`. Used by tests to prove that the agent and controller hash the same bytes.
 */
export function matcherEnvelopeJson(ast) {
    return JSON.stringify({
        version: ast.version,
        patterns: ast.patterns.map((pattern) => ({
            anchored: pattern.anchored,
            dirOnly: pattern.dirOnly,
            hasSlash: pattern.hasSlash,
            segments: pattern.segments.map((segment) => segment.kind === 'any-depth'
                ? { kind: 'any-depth' }
                : { kind: 'glob', glob: segment.glob }),
        })),
    });
}
export function matcherDigestOf(ast) {
    return `sha256:${crypto.createHash('sha256').update(matcherEnvelopeJson(ast), 'utf8').digest('hex')}`;
}
//# sourceMappingURL=matcher.js.map