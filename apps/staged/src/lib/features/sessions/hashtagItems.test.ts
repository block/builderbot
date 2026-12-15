import { beforeEach, describe, expect, it, vi } from 'vitest';
import type {
  Branch,
  BranchTimeline,
  HashtagItem,
  NoteTimelineItem,
  ProjectNote,
  ProjectRepo,
} from '../../types';
import { getBranchTimeline, listProjectNotes } from '../../commands';
import {
  buildProjectHashtagItems,
  createExtractedValueBuilder,
  findHashtagItemForReference,
  groupHashtagSections,
  hashtagSectionHeading,
  projectNotesToHashtagItems,
  renderHashtagTokens,
  timelineToHashtagItems,
} from './hashtagItems';

vi.mock('../../commands', () => ({
  getBranchTimeline: vi.fn(),
  listProjectNotes: vi.fn(),
}));

function branch(overrides: Partial<Branch> = {}): Branch {
  return {
    id: 'branch-1',
    projectId: 'project-1',
    projectRepoId: null,
    branchName: 'feature',
    baseBranch: 'main',
    prNumber: null,
    headRepo: null,
    branchType: 'local',
    workspaceName: null,
    workstationId: null,
    workspaceStatus: null,
    setupComplete: false,
    worktreePath: null,
    createdAt: 0,
    updatedAt: 0,
    prState: null,
    prChecksStatus: null,
    prReviewDecision: null,
    prMergeable: null,
    prDraft: null,
    prUrl: null,
    prUpdatedAt: null,
    prFetchedAt: null,
    prHeadSha: null,
    prTitle: null,
    deferredPush: null,
    deferredPushRequestedAt: null,
    ...overrides,
  };
}

function emptyTimeline(overrides: Partial<BranchTimeline> = {}): BranchTimeline {
  return {
    notes: [],
    commits: [],
    reviews: [],
    images: [],
    ...overrides,
  };
}

function projectNote(overrides: Partial<ProjectNote> = {}): ProjectNote {
  return {
    id: 'project-note-1',
    projectId: 'project-1',
    sessionId: null,
    title: 'Project note',
    content: '',
    createdAt: 0,
    updatedAt: 0,
    completedAt: 0,
    suggestedNextCommitStep: null,
    suggestedNextNoteStep: null,
    sessionStatus: null,
    completionReason: null,
    lastChatMessageAt: null,
    chatReadAt: null,
    readAt: null,
    rateLimitResetsAt: null,
    rateLimitKind: null,
    ...overrides,
  };
}

const projectNotes: ProjectNote[] = [];

beforeEach(() => {
  vi.mocked(getBranchTimeline).mockReset();
  vi.mocked(listProjectNotes).mockReset();
  vi.mocked(listProjectNotes).mockResolvedValue(projectNotes);
});

describe('timelineToHashtagItems', () => {
  it('uses only the commit subject for commit hashtag titles', () => {
    const timeline: BranchTimeline = emptyTimeline({
      commits: [
        {
          id: 'commit-id',
          sha: 'abcdef1234567890',
          shortSha: 'abcdef1',
          subject: 'Add branch picker filtering',
          author: 'Test User',
          authorEmail: 'test@example.com',
          isOwnCommit: true,
          timestamp: 1,
          sortTimestamp: 1,
          order: 0,
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
        },
      ],
    });

    expect(timelineToHashtagItems(timeline)).toContainEqual(
      expect.objectContaining({
        type: 'commit',
        id: 'abcdef1234567890',
        title: 'Add branch picker filtering',
      })
    );
  });

  it('sorts timeline references newest first across types', () => {
    const timeline: BranchTimeline = emptyTimeline({
      notes: [
        {
          id: 'old-note',
          title: 'Old note',
          content: '',
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
          isPollingForNote: false,
          createdAt: 1000,
          updatedAt: 1000,
          completedAt: 1000,
          suggestedNextCommitStep: null,
          suggestedNextNoteStep: null,
          subtype: null,
          lastChatMessageAt: null,
          chatReadAt: null,
          readAt: null,
        },
        {
          id: 'new-note',
          title: 'New note',
          content: '',
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
          isPollingForNote: false,
          createdAt: 5000,
          updatedAt: 5000,
          completedAt: 5000,
          suggestedNextCommitStep: null,
          suggestedNextNoteStep: null,
          subtype: null,
          lastChatMessageAt: null,
          chatReadAt: null,
          readAt: null,
        },
      ],
      commits: [
        {
          id: 'old-commit-id',
          sha: 'oldcommit',
          shortSha: 'oldcomm',
          subject: 'Old commit',
          author: 'Test User',
          authorEmail: 'test@example.com',
          isOwnCommit: true,
          timestamp: 2000,
          sortTimestamp: 2000,
          order: 0,
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
        },
        {
          id: 'new-commit-id',
          sha: 'newcommit',
          shortSha: 'newcomm',
          subject: 'New commit',
          author: 'Test User',
          authorEmail: 'test@example.com',
          isOwnCommit: true,
          timestamp: 6000,
          sortTimestamp: 6000,
          order: 1,
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
        },
      ],
      reviews: [
        {
          id: 'old-review',
          commitSha: 'oldcommit',
          scope: 'commit',
          sessionId: null,
          sessionStatus: null,
          sessionProvider: null,
          completionReason: null,
          title: 'Old review',
          commentCount: 0,
          annotationCount: 0,
          warningCount: 0,
          createdAt: 3000,
          updatedAt: 3000,
          completedAt: 3000,
        },
        {
          id: 'new-review',
          commitSha: 'newcommit',
          scope: 'commit',
          sessionId: null,
          sessionStatus: null,
          sessionProvider: null,
          completionReason: null,
          title: 'New review',
          commentCount: 0,
          annotationCount: 0,
          warningCount: 0,
          createdAt: 7000,
          updatedAt: 7000,
          completedAt: 7000,
        },
      ],
      images: [
        {
          id: 'old-image',
          filename: 'old.png',
          mimeType: 'image/png',
          sizeBytes: 1,
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
          createdAt: 4000,
        },
        {
          id: 'new-image',
          filename: 'new.png',
          mimeType: 'image/png',
          sizeBytes: 1,
          sessionId: null,
          sessionStatus: null,
          completionReason: null,
          createdAt: 8000,
        },
      ],
    });

    expect(timelineToHashtagItems(timeline).map((item) => `${item.type}:${item.id}`)).toEqual([
      'image:new-image',
      'review:new-review',
      'commit:newcommit',
      'note:new-note',
      'image:old-image',
      'review:old-review',
      'commit:oldcommit',
      'note:old-note',
    ]);
  });

  // A note written as one line stores its whole text in the title and has no
  // body, so it is saved with no completion time on older rows — the same shape
  // as a session note still generating. Only the latter is pending.
  it('lists a bodyless standalone note but not a generating session note', () => {
    const pending: Omit<NoteTimelineItem, 'id' | 'title' | 'sessionId'> = {
      content: '',
      sessionStatus: null,
      completionReason: null,
      isPollingForNote: false,
      createdAt: 1000,
      updatedAt: 1000,
      completedAt: null,
      suggestedNextCommitStep: null,
      suggestedNextNoteStep: null,
      subtype: null,
      lastChatMessageAt: null,
      chatReadAt: null,
      readAt: null,
    };
    const timeline = emptyTimeline({
      notes: [
        {
          ...pending,
          id: 'written-note',
          title: 'Bump the lockfile before release',
          sessionId: null,
          subtype: 'written',
        },
        { ...pending, id: 'generating-note', title: 'Working on it', sessionId: 'session-1' },
      ],
    });

    const items = timelineToHashtagItems(timeline);
    expect(items.map((item) => item.id)).toEqual(['written-note']);
    // With an item in hand, an existing `#note:<id>` token resolves and renders
    // its title instead of the raw id.
    expect(findHashtagItemForReference(items, 'note', 'written-note')).toEqual(
      expect.objectContaining({ type: 'note', title: 'Bump the lockfile before release' })
    );
  });
});

describe('projectNotesToHashtagItems', () => {
  it('sorts project notes newest first without a generic subtitle', () => {
    const items = projectNotesToHashtagItems([
      projectNote({ id: 'old-project-note', title: 'Old project note', completedAt: 1000 }),
      projectNote({ id: 'new-project-note', title: 'New project note', completedAt: 2000 }),
    ]);

    expect(items.map((item) => item.id)).toEqual(['new-project-note', 'old-project-note']);
    expect(items[0]).not.toHaveProperty('subtitle');
  });
});

describe('findHashtagItemForReference', () => {
  it('resolves #note project-note aliases after exact note matches', () => {
    const items: HashtagItem[] = [
      {
        type: 'project-note',
        id: 'shared-id',
        title: 'Project note',
        color: '--note-color',
        bgColor: '--note-bg',
      },
      {
        type: 'note',
        id: 'shared-id',
        title: 'Branch note',
        color: '--note-color',
        bgColor: '--note-bg',
      },
      {
        type: 'project-note',
        id: 'project-only',
        title: 'Project only',
        color: '--note-color',
        bgColor: '--note-bg',
      },
    ];

    expect(findHashtagItemForReference(items, 'note', 'shared-id')).toEqual(
      expect.objectContaining({ type: 'note', title: 'Branch note' })
    );
    expect(findHashtagItemForReference(items, 'note', 'project-only')).toEqual(
      expect.objectContaining({ type: 'project-note', title: 'Project only' })
    );
  });
});

describe('renderHashtagTokens', () => {
  it('renders project notes from #note aliases and keeps #project-note accepted', () => {
    const items = projectNotesToHashtagItems([
      projectNote({ id: 'project-note-1', title: 'Project note title' }),
    ]);

    const noteAliasHtml = renderHashtagTokens('See #note:project-note-1', items);
    expect(noteAliasHtml).toContain('Project note title');
    expect(noteAliasHtml).toContain('data-hashtag-ref="#note:project-note-1"');
    expect(noteAliasHtml).toContain('data-hashtag-type="project-note"');
    expect(noteAliasHtml).toContain('data-hashtag-id="project-note-1"');

    const projectNoteHtml = renderHashtagTokens('See #project-note:project-note-1', items);
    expect(projectNoteHtml).toContain('Project note title');
    expect(projectNoteHtml).toContain('data-hashtag-ref="#project-note:project-note-1"');
    expect(projectNoteHtml).toContain('data-hashtag-type="project-note"');
  });

  it('renders each hashtag kind with its own type class', () => {
    const html = renderHashtagTokens('#note:n1 #commit:deadbeef #review:r1 #image:i1', []);

    expect(html).toContain('hashtag-badge type-note');
    expect(html).toContain('hashtag-badge type-commit');
    expect(html).toContain('hashtag-badge type-review');
    expect(html).toContain('hashtag-badge type-image');
    // Colours come from those classes, never an inline style attribute.
    expect(html).not.toContain('style=');
  });

  it('resolves references that sit next to sentence punctuation', () => {
    const items: HashtagItem[] = [
      {
        type: 'note',
        id: 'note-1',
        title: 'Child note title',
        color: '--note-color',
        bgColor: '--note-bg',
      },
    ];

    // Agents are prompted to cite children inline, so the id is routinely
    // followed by prose punctuation — ASCII or Unicode, and (for em-dashes
    // and ellipses) with no whitespace in between. It must stay out of the
    // token: otherwise the badge shows a raw id and a click resolves nothing.
    for (const text of [
      'Collected in #note:note-1.',
      'Collected in (#note:note-1),',
      'Collected in #note:note-1—also prose',
      'Collected in “#note:note-1”',
      'Collected in #note:note-1…',
    ]) {
      const html = renderHashtagTokens(text, items);
      expect(html).toContain('Child note title');
      expect(html).toContain('data-hashtag-ref="#note:note-1"');
      expect(html).toContain('data-hashtag-id="note-1"');
    }

    // The punctuation itself survives as text, outside the badge.
    expect(renderHashtagTokens('See #note:note-1.', items)).toMatch(/<\/span>\.$/);
    expect(renderHashtagTokens('See #note:note-1—also', items)).toMatch(/<\/span>—also$/);
  });

  it('stops the id at the first character outside the id shape', () => {
    // Ids are uuids or hex shas: alphanumerics with interior hyphens. Anything
    // else — at any position, not just token-final — is surrounding prose.
    const html = renderHashtagTokens('#note:a1.b2).', []);
    expect(html).toContain('data-hashtag-id="a1"');
    expect(html).toMatch(/<\/span>\.b2\)\.$/);

    // Interior hyphens stay in the id; a trailing hyphen is left as text.
    expect(renderHashtagTokens('#note:note-1-x', [])).toContain('data-hashtag-id="note-1-x"');
    expect(renderHashtagTokens('#note:note-1- next', [])).toContain('data-hashtag-id="note-1"');
  });

  it('can render presentational badges without interaction attributes', () => {
    const html = renderHashtagTokens(
      'See #note:note-1',
      [
        {
          type: 'note',
          id: 'note-1',
          title: 'Note title',
          color: '--note-color',
          bgColor: '--note-bg',
        },
      ],
      { interactive: false }
    );

    expect(html).toContain('class="hashtag-badge type-note stable-raster stable-raster-glyphs"');
    expect(html).toContain('Note title');
    expect(html).toContain('viewBox="0 0 24 24"');
    expect(html).not.toContain('style=');
    expect(html).toContain('data-hashtag-type="note"');
    expect(html).toContain('data-hashtag-id="note-1"');
    expect(html).not.toContain('role="button"');
    expect(html).not.toContain('tabindex="0"');
    expect(html).not.toContain('data-hashtag-ref');
  });
});

describe('createExtractedValueBuilder', () => {
  it('inserts a space between a token and immediately following text', () => {
    const builder = createExtractedValueBuilder();
    builder.appendToken('#note:note-1');
    builder.appendText('some words');

    expect(builder.value).toBe('#note:note-1 some words');
  });

  it('does not add a space when the following text already starts with whitespace', () => {
    const builder = createExtractedValueBuilder();
    builder.appendText('Re: ');
    builder.appendToken('#note:note-1');
    builder.appendText(' already spaced');

    expect(builder.value).toBe('Re: #note:note-1 already spaced');
  });

  it('does not add a space before a newline after a token', () => {
    const builder = createExtractedValueBuilder();
    builder.appendToken('#commit:abc123');
    builder.appendText('\nnext line');

    expect(builder.value).toBe('#commit:abc123\nnext line');
  });

  it('separates adjacent tokens even across empty text chunks', () => {
    const builder = createExtractedValueBuilder();
    builder.appendToken('#note:note-1');
    builder.appendText('');
    builder.appendToken('#commit:abc123');

    expect(builder.value).toBe('#note:note-1 #commit:abc123');
  });

  it('does not add a trailing space after a token at the end', () => {
    const builder = createExtractedValueBuilder();
    builder.appendText('see ');
    builder.appendToken('#note:note-1');

    expect(builder.value).toBe('see #note:note-1');
  });

  it('joins plain text chunks without inserting spaces', () => {
    const builder = createExtractedValueBuilder();
    builder.appendText('hel');
    builder.appendText('lo');

    expect(builder.value).toBe('hello');
  });
});

describe('buildProjectHashtagItems', () => {
  it('does not load timelines for branches that are not timeline-ready', async () => {
    vi.mocked(getBranchTimeline).mockResolvedValue(emptyTimeline());

    await buildProjectHashtagItems('project-1', [
      branch({ id: 'local-unready', branchType: 'local', worktreePath: null }),
      branch({ id: 'local-ready', branchType: 'local', worktreePath: '/tmp/repo' }),
      branch({ id: 'remote-starting', branchType: 'remote', workspaceStatus: 'starting' }),
      branch({ id: 'remote-ready', branchType: 'remote', workspaceStatus: 'running' }),
    ]);

    expect(getBranchTimeline).toHaveBeenCalledTimes(2);
    expect(getBranchTimeline).toHaveBeenNthCalledWith(1, 'local-ready');
    expect(getBranchTimeline).toHaveBeenNthCalledWith(2, 'remote-ready');
  });

  it('reuses provided project notes instead of fetching them again', async () => {
    vi.mocked(getBranchTimeline).mockResolvedValue(emptyTimeline());

    const items = await buildProjectHashtagItems('project-1', [], undefined, [
      projectNote({ id: 'provided-note', title: 'Provided note' }),
    ]);

    expect(listProjectNotes).not.toHaveBeenCalled();
    expect(items).toContainEqual(
      expect.objectContaining({
        type: 'project-note',
        id: 'provided-note',
        title: 'Provided note',
      })
    );
  });

  // A project can hold several branches of one repository. Their references
  // carry the same repo, so only the branch tells them apart.
  describe('with several branches of one repository', () => {
    const repoRow = (overrides: Partial<ProjectRepo> = {}): ProjectRepo => ({
      id: 'repo-1',
      projectId: 'project-1',
      githubRepo: 'acme/widgets',
      subpath: null,
      isPrimary: true,
      reason: null,
      createdAt: 0,
      updatedAt: 0,
      ...overrides,
    });
    const ready = (overrides: Partial<Branch>): Branch =>
      branch({ projectRepoId: 'repo-1', worktreePath: '/tmp/repo', ...overrides });
    const note = (id: string, title: string, completedAt: number): NoteTimelineItem =>
      ({
        id,
        title,
        content: '',
        sessionId: null,
        createdAt: completedAt,
        completedAt,
      }) as NoteTimelineItem;

    /** Answers each branch's timeline with one note named after the branch. */
    function oneNotePerBranch(completedAtByBranch: Record<string, number>) {
      vi.mocked(getBranchTimeline).mockImplementation(async (branchId: string) =>
        emptyTimeline({
          notes: [note(`note-${branchId}`, `Note on ${branchId}`, completedAtByBranch[branchId])],
        })
      );
    }

    /** The dropdown's sections as their heading and the titles under it. */
    function sectionsOf(items: HashtagItem[]) {
      return groupHashtagSections(items).map((section) => ({
        heading: section.label ?? [section.repoSlug, section.repoSubpath, section.branch],
        titles: section.items.map((item) => item.title),
      }));
    }

    it('leaves a repo with one branch under the repo alone', async () => {
      oneNotePerBranch({ a: 1 });

      const items = await buildProjectHashtagItems(
        'project-1',
        [ready({ id: 'a', branchName: 'feature-a' })],
        new Map([['repo-1', repoRow()]]),
        []
      );

      expect(items).toHaveLength(1);
      expect(items[0]).toMatchObject({ branchName: 'feature-a', repoSlug: 'acme/widgets' });
      expect(items[0]).not.toHaveProperty('sectionBranch');
      expect(sectionsOf(items)).toEqual([
        { heading: ['acme/widgets', null, undefined], titles: ['Note on a'] },
      ]);
    });

    it("lists each branch's references under that branch", async () => {
      oneNotePerBranch({ a: 1, b: 2, other: 3 });

      const items = await buildProjectHashtagItems(
        'project-1',
        [
          ready({ id: 'a', branchName: 'feature-a' }),
          ready({ id: 'b', branchName: 'feature-b' }),
          ready({ id: 'other', branchName: 'feature-a', projectRepoId: 'repo-2' }),
        ],
        new Map([
          ['repo-1', repoRow()],
          ['repo-2', repoRow({ id: 'repo-2', githubRepo: 'acme/gadgets', isPrimary: false })],
        ]),
        [projectNote({ id: 'p1', title: 'Plan' })]
      );

      // Newest first, as the items are; the other repo has one branch and
      // keeps its repo heading, though that branch shares a sibling's name.
      expect(sectionsOf(items)).toEqual([
        { heading: 'Project notes', titles: ['Plan'] },
        { heading: ['acme/gadgets', null, undefined], titles: ['Note on other'] },
        { heading: ['acme/widgets', null, 'feature-b'], titles: ['Note on b'] },
        { heading: ['acme/widgets', null, 'feature-a'], titles: ['Note on a'] },
      ]);
      // Options are numbered across the sections in that order.
      expect(groupHashtagSections(items).map((section) => section.startIndex)).toEqual([
        0, 1, 2, 3,
      ]);
    });

    it('names the branch of a repo whose other branch has no timeline yet', async () => {
      oneNotePerBranch({ a: 1 });

      const items = await buildProjectHashtagItems(
        'project-1',
        [
          ready({ id: 'a', branchName: 'feature-a' }),
          ready({ id: 'b', branchName: 'feature-b', worktreePath: null }),
        ],
        new Map([['repo-1', repoRow()]]),
        []
      );

      expect(getBranchTimeline).toHaveBeenCalledTimes(1);
      expect(sectionsOf(items)).toEqual([
        { heading: ['acme/widgets', null, 'feature-a'], titles: ['Note on a'] },
      ]);
    });

    it('keeps the same repo under two subpaths apart, each under its repo', async () => {
      oneNotePerBranch({ a: 1, b: 2 });

      const items = await buildProjectHashtagItems(
        'project-1',
        [
          ready({ id: 'a', branchName: 'feature-a' }),
          ready({ id: 'b', branchName: 'feature-b', projectRepoId: 'repo-2' }),
        ],
        new Map([
          ['repo-1', repoRow({ subpath: 'apps/one' })],
          ['repo-2', repoRow({ id: 'repo-2', subpath: 'apps/two', isPrimary: false })],
        ]),
        []
      );

      expect(sectionsOf(items)).toEqual([
        { heading: ['acme/widgets', 'apps/two', undefined], titles: ['Note on b'] },
        { heading: ['acme/widgets', 'apps/one', undefined], titles: ['Note on a'] },
      ]);
    });
  });
});

describe('hashtagSectionHeading', () => {
  const item = (overrides: Partial<HashtagItem>): HashtagItem => ({
    type: 'note',
    id: 'n1',
    title: 'Note',
    color: '--note-color',
    bgColor: '--note-bg',
    ...overrides,
  });

  it('heads project notes and repo-less references in words', () => {
    expect(hashtagSectionHeading(item({ type: 'project-note' }))).toEqual({
      key: 'project-notes',
      label: 'Project notes',
    });
    // A project note is listed with the project's notes whatever else it has.
    expect(
      hashtagSectionHeading(item({ type: 'project-note', repoSlug: 'acme/widgets' })).label
    ).toBe('Project notes');
    expect(hashtagSectionHeading(item({ branchName: 'feature-a' }))).toEqual({
      key: 'branch-references',
      label: 'Branch references',
    });
  });

  it('heads a repo section with the repo, and the branch only when the item names one', () => {
    const plain = hashtagSectionHeading(
      item({ repoSlug: 'acme/widgets', repoSubpath: 'apps/one', branchName: 'feature-a' })
    );
    expect(plain).toMatchObject({ repoSlug: 'acme/widgets', repoSubpath: 'apps/one' });
    expect(plain).not.toHaveProperty('branch');

    const onBranch = hashtagSectionHeading(
      item({ repoSlug: 'acme/widgets', repoSubpath: 'apps/one', sectionBranch: 'feature-a' })
    );
    expect(onBranch).toMatchObject({
      repoSlug: 'acme/widgets',
      repoSubpath: 'apps/one',
      branch: 'feature-a',
    });
  });

  it('gives every repo, subpath and branch a key of its own', () => {
    const keys = [
      item({ repoSlug: 'acme/widgets' }),
      item({ repoSlug: 'acme/widgets', repoSubpath: 'feature-a' }),
      item({ repoSlug: 'acme/widgets', sectionBranch: 'feature-a' }),
      item({ repoSlug: 'acme/widgets', sectionBranch: 'feature-b' }),
      item({ repoSlug: 'acme/widgets', repoSubpath: 'apps', sectionBranch: 'feature-a' }),
      item({ repoSlug: 'acme/gadgets', sectionBranch: 'feature-a' }),
    ].map((each) => hashtagSectionHeading(each).key);

    expect(new Set(keys).size).toBe(keys.length);
  });
});
