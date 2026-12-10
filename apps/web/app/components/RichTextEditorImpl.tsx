import { useEffect, useRef, type ReactNode } from 'react';
import { EditorContent, useEditor } from '@tiptap/react';
import { BubbleMenu } from '@tiptap/react/menus';
import StarterKit from '@tiptap/starter-kit';
import { Markdown } from '@tiptap/markdown';
import { Placeholder } from '@tiptap/extensions';
import {
  Bold,
  Code,
  Italic,
  Link as LinkIcon,
  RemoveFormatting,
  Strikethrough,
} from 'lucide-react';
import { cn } from '@/lib/utils';
import { normalizeEditorHtml } from '@/lib/rich-text-html';

export type RichTextFormat = 'markdown' | 'html';

export interface RichTextEditorProps {
  /** Markdown when `format="markdown"`, HTML when `format="html"`. */
  value: string;
  onChange: (value: string) => void;
  /** Fired when the editable surface loses focus (used for autosave). */
  onBlur?: () => void;
  /** `"markdown"` for tasks/routines; `"html"` for Google-owned events. */
  format?: RichTextFormat;
  placeholder?: string;
  /** Disables editing and hides the selection bubble menu. */
  disabled?: boolean;
  /** Extra classes for the outer border container. */
  className?: string;
}

/**
 * The app's one WYSIWYG description field.
 *
 * Markdown is the storage format for tasks/routines (ADR 0015); the editor is
 * deliberately unaware of that beyond `getMarkdown()`. Event descriptions use
 * the same component with `format="html"` because Google owns their markup.
 *
 * Keeping the TipTap surface here means swapping the editor later is a
 * one-file change: callers only pass a string in and get a string out.
 */
export function RichTextEditorImpl({
  value,
  onChange,
  onBlur,
  format = 'markdown',
  placeholder = 'Add more details...',
  disabled = false,
  className,
}: RichTextEditorProps) {
  // Editor callbacks are captured when the editor is created. Refs keep them
  // current without recreating the editor on every parent render.
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;
  const onBlurRef = useRef(onBlur);
  onBlurRef.current = onBlur;
  const lastValueRef = useRef(value);

  const editor = useEditor(
    {
      extensions: [
        StarterKit.configure({
          heading: { levels: [1, 2, 3] },
          link: {
            openOnClick: false,
            autolink: true,
            linkOnPaste: true,
            HTMLAttributes: {
              rel: 'noopener noreferrer nofollow',
              target: '_blank',
            },
          },
        }),
        ...(format === 'markdown'
          ? [
              Markdown.configure({
                // Single newlines are hard breaks so existing plain-text
                // descriptions keep their shape.
                markedOptions: { gfm: true, breaks: true },
              }),
            ]
          : []),
        Placeholder.configure({ placeholder }),
      ],
      content: value,
      contentType: format,
      editable: !disabled,
      editorProps: {
        attributes: {
          class: 'sanctuary-editor-content rich-text-content',
          'aria-label': 'Description',
          title:
            'Markdown shortcuts: **bold**, *italic*, # heading, - list, 1. numbered, > quote',
        },
        handleKeyDown: (_view, event) => {
          // Match the old textarea contract: Cmd/Ctrl+Enter blurs to commit.
          if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) {
            event.preventDefault();
            (event.target as HTMLElement | null)?.blur();
            return true;
          }
          return false;
        },
      },
      onUpdate: ({ editor }) => {
        const raw =
          format === 'markdown' ? editor.getMarkdown() : editor.getHTML();
        // Markdown ends with a newline and HTML with an empty `<p>`; trim both
        // so a no-op edit does not churn `updated_at` or store blank lines.
        const next =
          format === 'html' ? normalizeEditorHtml(raw) : raw.trimEnd();
        if (next === lastValueRef.current) return;
        lastValueRef.current = next;
        onChangeRef.current(next);
      },
      onBlur: () => onBlurRef.current?.(),
    },
    [format, disabled],
  );

  // External resets (opening a different task/routine, clearing the form)
  // must win over the editor's current document. The last-emitted guard
  // prevents echoing the parent's own update back into the editor.
  useEffect(() => {
    if (!editor || value === lastValueRef.current) return;
    lastValueRef.current = value;
    editor.commands.setContent(value, { contentType: format });
  }, [editor, value, format]);

  useEffect(() => {
    if (!editor) return;
    editor.setEditable(!disabled);
  }, [editor, disabled]);

  if (!editor) {
    return (
      <div
        className={cn(
          'rounded-xl border border-input bg-background px-4 py-3 text-sm text-muted-foreground',
          className,
        )}
      >
        Loading editor…
      </div>
    );
  }

  const setLink = () => {
    const previous =
      (editor.getAttributes('link').href as string | undefined) ?? '';
    const raw = window.prompt('Link URL', previous || 'https://');
    if (raw === null) return;
    const trimmed = raw.trim();
    if (!trimmed) {
      editor.chain().focus().extendMarkRange('link').unsetLink().run();
      return;
    }
    const href = normalizeHref(trimmed);
    if (!href) {
      window.alert('Use an http(s) or mailto link.');
      return;
    }
    editor.chain().focus().extendMarkRange('link').setLink({ href }).run();
  };

  return (
    <>
      <BubbleMenu
        editor={editor}
        // Stay inside the dialog/inspector that owns the editor: clicking a
        // body-level floating menu would read as an outside interaction and
        // close the surrounding dialog. The fallback is only for standalone
        // editor surfaces.
        appendTo={() => {
          const dom = editor.view.dom;
          return (
            (dom.closest('[data-event-inspector]') as HTMLElement | null) ??
            (dom.closest('[role="dialog"]') as HTMLElement | null) ??
            document.body
          );
        }}
        options={{ placement: 'top', offset: 8, flip: true, shift: true }}
        className="pointer-events-auto z-[80] flex items-center gap-0.5 rounded-lg border border-border bg-popover p-1 shadow-lg"
        role="toolbar"
        aria-label="Formatting"
      >
        <BubbleButton
          label="Bold"
          active={editor.isActive('bold')}
          onClick={() => editor.chain().focus().toggleBold().run()}
        >
          <Bold className="h-3.5 w-3.5" />
        </BubbleButton>
        <BubbleButton
          label="Italic"
          active={editor.isActive('italic')}
          onClick={() => editor.chain().focus().toggleItalic().run()}
        >
          <Italic className="h-3.5 w-3.5" />
        </BubbleButton>
        <BubbleButton
          label="Strikethrough"
          active={editor.isActive('strike')}
          onClick={() => editor.chain().focus().toggleStrike().run()}
        >
          <Strikethrough className="h-3.5 w-3.5" />
        </BubbleButton>
        <BubbleButton
          label="Inline code"
          active={editor.isActive('code')}
          onClick={() => editor.chain().focus().toggleCode().run()}
        >
          <Code className="h-3.5 w-3.5" />
        </BubbleButton>

        <BubbleDivider />

        <BubbleButton
          label="Link"
          active={editor.isActive('link')}
          onClick={setLink}
        >
          <LinkIcon className="h-3.5 w-3.5" />
        </BubbleButton>
        <BubbleButton
          label="Clear formatting"
          onClick={() =>
            editor.chain().focus().unsetAllMarks().clearNodes().run()
          }
        >
          <RemoveFormatting className="h-3.5 w-3.5" />
        </BubbleButton>
      </BubbleMenu>

      <div
        className={cn(
          'overflow-hidden rounded-xl border border-input bg-background transition-all',
          'focus-within:border-primary focus-within:ring-2 focus-within:ring-primary/20',
          disabled && 'opacity-60',
          className,
        )}
      >
        <EditorContent editor={editor} />
      </div>
    </>
  );
}

function BubbleButton({
  label,
  active = false,
  onClick,
  children,
}: {
  label: string;
  active?: boolean;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      aria-label={label}
      aria-pressed={active}
      title={label}
      // Keep the editor selection while pressing a bubble action.
      onMouseDown={(e) => e.preventDefault()}
      onClick={onClick}
      className={cn(
        'rounded-md p-1.5 text-muted-foreground transition-colors hover:bg-muted hover:text-foreground',
        active && 'bg-muted text-primary',
      )}
    >
      {children}
    </button>
  );
}

function BubbleDivider() {
  return <span className="mx-0.5 h-4 w-px shrink-0 bg-border/70" aria-hidden />;
}

/** Only http(s) and mailto links leave the editor. */
function normalizeHref(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/^(https?:|mailto:)/i.test(trimmed)) return trimmed;
  // A bare domain is friendly enough to upgrade; anything else is refused.
  if (/^[\w.-]+\.[a-z]{2,}(\/.*)?$/i.test(trimmed)) return `https://${trimmed}`;
  return null;
}
