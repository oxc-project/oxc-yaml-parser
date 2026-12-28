//! The parser: consumes scanner tokens and builds the AST.
//!
//! The scanner (libyaml-style) already synthesizes `Block*Start`/`BlockEnd`
//! and implicit `FlowMapping*` tokens, so this layer walks a well-structured
//! token stream with an explicit container stack (no input-dependent recursion).

use crate::{
    ast::*,
    error::{Error, ErrorKind},
    pos::Span,
    scanner::{BlockHeaderIndex, ScalarStyle, Scanner, Token, TokenKind},
};
use oxc_allocator::{Allocator, Box, Vec};

type ParseResult<T> = Result<T, Error>;

pub struct Parser<'a> {
    allocator: &'a Allocator,
    source: &'a str,
    scanner: Scanner<'a>,
    peeked: Option<Token>,
    frames: Vec<'a, ParentFrame<'a>>,
}

/// Lightweight descriptor for starting a new container frame without
/// allocating or copying its child `Vec` until the loop switches to it.
struct ContainerStart<'a> {
    props: Option<Box<'a, Props>>,
    start: u32,
    kind: ContainerKind,
}

#[derive(Clone, Copy)]
enum ContainerKind {
    Sequence,
    IndentlessSequence,
    BlockMapping,
    FlowMapping,
    FlowSequence,
}

/// Result of attempting to begin a node at the current cursor.
enum OptionalNode<'a> {
    None,
    Leaf(Box<'a, Node<'a>>),
    Container(ContainerStart<'a>),
}

/// Result of parsing the key portion of a mapping entry after consuming `Key`.
enum KeyStep<'a> {
    Done(Option<MappingKey<'a>>),
    Container(ContainerStart<'a>),
}

/// The active container currently being populated in the inner sibling loop.
struct ActiveFrame<'a> {
    props: Option<Box<'a, Props>>,
    start: u32,
    kind: ActiveKind<'a>,
}

enum ActiveKind<'a> {
    Sequence { children: Vec<'a, SequenceItem<'a>>, indentless: bool },
    BlockMapping { children: Vec<'a, MappingItem<'a>> },
    FlowMapping { children: Vec<'a, MappingItem<'a>> },
    FlowSequence { children: Vec<'a, FlowSequenceEntry<'a>> },
}

/// A suspended ancestor container waiting on [`Parser::frames`] for a child
/// container to finish.
struct ParentFrame<'a> {
    props: Option<Box<'a, Props>>,
    start: u32,
    kind: ParentKind<'a>,
}

enum ParentKind<'a> {
    Sequence {
        children: Vec<'a, SequenceItem<'a>>,
        entry_start: u32,
        indentless: bool,
    },
    BlockMappingKey {
        children: Vec<'a, MappingItem<'a>>,
        key_start: u32,
        explicit: bool,
    },
    BlockMappingValue {
        children: Vec<'a, MappingItem<'a>>,
    },
    FlowMappingKey {
        children: Vec<'a, MappingItem<'a>>,
        key_start: u32,
        explicit: bool,
    },
    FlowMappingValue {
        children: Vec<'a, MappingItem<'a>>,
    },
    FlowMappingLoneNode {
        children: Vec<'a, MappingItem<'a>>,
    },
    FlowSequenceItem {
        children: Vec<'a, FlowSequenceEntry<'a>>,
    },
    FlowSequenceKey {
        children: Vec<'a, FlowSequenceEntry<'a>>,
        key_start: u32,
        explicit: bool,
        implicit: bool,
    },
    FlowSequenceValue {
        children: Vec<'a, FlowSequenceEntry<'a>>,
        implicit: bool,
    },
}

impl<'a> Parser<'a> {
    pub fn new(allocator: &'a Allocator, source: &'a str) -> Self {
        Self {
            allocator,
            source,
            scanner: Scanner::new(allocator, source),
            peeked: None,
            frames: Vec::new_in(&allocator),
        }
    }

    /// Parse the source into a [`Root`].
    ///
    /// # Errors
    /// Returns the first syntax error encountered. No partial AST is produced.
    #[expect(clippy::cast_possible_truncation)] // guarded right below
    pub fn parse(mut self) -> ParseResult<Root<'a>> {
        if u32::try_from(self.source.len()).is_err() {
            return Err(Error::new(ErrorKind::SourceTooLong, Span::empty(0)));
        }
        let source_len = self.source.len() as u32;

        let first = self.next()?;
        debug_assert_eq!(first.kind, TokenKind::StreamStart);

        let mut children = Vec::new_in(&self.allocator);
        loop {
            if self.peek_kind()? == TokenKind::StreamEnd {
                break;
            }
            children.push(self.parse_document()?);
        }

        // The scanner collected comments directly in the arena; move them out.
        let comments = std::mem::replace(&mut self.scanner.comments, Vec::new_in(&self.allocator));

        Ok(Root { span: Span::new(0, source_len), children, comments })
    }

    // ---------------------------------------------------------------- tokens

    #[inline(never)]
    fn next_from_scanner(&mut self) -> ParseResult<Token> {
        self.scanner.next_token()?.ok_or_else(|| {
            Error::point(ErrorKind::UnexpectedEof, self.source.len().saturating_sub(1))
        })
    }

    #[inline]
    fn next(&mut self) -> ParseResult<Token> {
        if let Some(t) = self.peeked.take() {
            return Ok(t);
        }
        self.next_from_scanner()
    }

    #[inline]
    fn peek(&mut self) -> ParseResult<&Token> {
        if self.peeked.is_none() {
            let token = self.next_from_scanner()?;
            self.peeked = Some(token);
        }
        Ok(self.peeked.as_ref().unwrap())
    }

    #[inline]
    fn peek_kind(&mut self) -> ParseResult<TokenKind> {
        Ok(self.peek()?.kind)
    }

    /// Consume the already-peeked token (caller must have just inspected it).
    #[inline]
    fn take_peeked(&mut self) -> Token {
        self.peeked.take().expect("peeked token must be present")
    }

    #[inline]
    fn eat(&mut self, kind: TokenKind) -> ParseResult<Option<Token>> {
        if self.peek()?.kind == kind { Ok(self.peeked.take()) } else { Ok(None) }
    }

    #[inline]
    fn alloc<T>(&self, value: T) -> Box<'a, T> {
        Box::new_in(value, &self.allocator)
    }

    /// Parse a document body node if the next token can start one, else `None`.
    fn parse_optional_node(&mut self) -> ParseResult<Option<Box<'a, Node<'a>>>> {
        match self.begin_optional_node(false)? {
            OptionalNode::None => Ok(None),
            OptionalNode::Leaf(node) => Ok(Some(node)),
            OptionalNode::Container(start) => self.parse_container(start).map(Some),
        }
    }

    // -------------------------------------------------------------- documents

    fn parse_document(&mut self) -> ParseResult<Document<'a>> {
        let head_start = self.peek()?.span.start;
        let mut directives = Vec::new_in(&self.allocator);
        while self.peek_kind()? == TokenKind::Directive {
            let token = self.take_peeked();
            directives.push(self.build_directive(token));
        }
        let head_end = directives.last().map_or(head_start, |d: &Directive<'a>| d.span.end);

        let directives_end_marker = self.eat(TokenKind::DocumentStart)?.map(|t| t.span);
        if !directives.is_empty() && directives_end_marker.is_none() {
            return Err(Error::new(
                ErrorKind::ExpectedDocumentStart,
                Span::new(head_start, head_end),
            ));
        }

        let head = DocumentHead {
            span: Span::new(head_start, directives_end_marker.map_or(head_end, |s| s.end)),
            directives,
        };

        let content = self.parse_optional_node()?;

        let body_span = content.as_ref().map_or_else(
            || Span::empty(directives_end_marker.map_or(head_start, |s| s.end)),
            |node| node.span,
        );
        let body = DocumentBody { span: body_span, content };

        let document_end_marker = self.eat(TokenKind::DocumentEnd)?.map(|t| t.span);
        // Without an explicit `...`, the next document must be introduced by
        // `---` or directives (or the stream must end); after a `...`, a bare
        // document may follow, so anything goes.
        if document_end_marker.is_none() {
            match self.peek_kind()? {
                TokenKind::StreamEnd | TokenKind::DocumentStart | TokenKind::Directive => {}
                _ => {
                    let span = self.peek()?.span;
                    return Err(Error::new(ErrorKind::ExpectedDocumentEnd, span));
                }
            }
        }

        // The head is peeked first, so `head_start` is the document start; the
        // body/head end is the document end unless a `...` marker follows.
        let span_end = document_end_marker.map_or(body.span.end.max(head.span.end), |s| s.end);

        Ok(Document {
            span: Span::new(head_start, span_end),
            head,
            body,
            directives_end_marker,
            document_end_marker,
        })
    }

    fn build_directive(&self, token: Token) -> Directive<'a> {
        let text = token.span.slice(self.source);
        let mut words = text.trim_start_matches('%').split_ascii_whitespace();
        let name = words.next().unwrap_or("");
        let parameters = Vec::from_iter_in(words, &self.allocator);
        Directive { span: token.span, name, parameters }
    }

    // ------------------------------------------------------------------ nodes

    #[cold]
    #[inline(never)]
    fn parse_props(&mut self) -> ParseResult<Props> {
        let mut props = Props { anchor: None, tag: None };
        loop {
            match self.peek_kind()? {
                TokenKind::Anchor => {
                    let token = self.take_peeked();
                    if props.anchor.is_some() {
                        return Err(Error::new(ErrorKind::DuplicatedNodeProperty, token.span));
                    }
                    props.anchor = Some(Anchor { span: token.span });
                }
                TokenKind::Tag => {
                    let token = self.take_peeked();
                    if props.tag.is_some() {
                        return Err(Error::new(ErrorKind::DuplicatedNodeProperty, token.span));
                    }
                    props.tag = Some(Tag { span: token.span });
                }
                _ => break,
            }
        }
        Ok(props)
    }

    /// Start parsing a node if the next token can start one, else `None`.
    ///
    /// `allow_indentless`: whether a bare `BlockEntry` starts an indentless
    /// sequence. Only mapping key/value position allows one (YAML `seq-spaces`);
    /// in sequence-item position `- !!tag\n- next` is an empty tagged node
    /// followed by the parent's next entry.
    fn begin_optional_node(&mut self, allow_indentless: bool) -> ParseResult<OptionalNode<'a>> {
        let token = *self.peek()?;
        match token.kind {
            TokenKind::Scalar(ScalarStyle::Plain, _) => {
                self.peeked = None;
                let content = Content::Plain(
                    self.alloc(Plain { span: token.span, multiline: token.multiline }),
                );
                Ok(OptionalNode::Leaf(self.alloc(Node {
                    span: token.span,
                    props: Props { anchor: None, tag: None },
                    content,
                })))
            }
            TokenKind::Scalar(style, header_index) => {
                self.peeked = None;
                let content = self.build_scalar(style, header_index, token.span, token.multiline);
                Ok(OptionalNode::Leaf(self.alloc(Node {
                    span: token.span,
                    props: Props { anchor: None, tag: None },
                    content,
                })))
            }
            TokenKind::BlockMappingStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: None,
                    start: token.span.start,
                    kind: ContainerKind::BlockMapping,
                }))
            }
            TokenKind::BlockSequenceStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: None,
                    start: token.span.start,
                    kind: ContainerKind::Sequence,
                }))
            }
            // A `BlockEntry` with no preceding `BlockSequenceStart` is an
            // indentless sequence (a sequence at the same indentation as its
            // parent mapping key: `key:\n- a`).
            TokenKind::BlockEntry if allow_indentless => {
                Ok(OptionalNode::Container(ContainerStart {
                    props: None,
                    start: token.span.start,
                    kind: ContainerKind::IndentlessSequence,
                }))
            }
            TokenKind::FlowSequenceStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: None,
                    start: token.span.start,
                    kind: ContainerKind::FlowSequence,
                }))
            }
            TokenKind::FlowMappingStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: None,
                    start: token.span.start,
                    kind: ContainerKind::FlowMapping,
                }))
            }
            TokenKind::Alias => {
                self.peeked = None;
                let content = Content::Alias(self.alloc(Alias { span: token.span }));
                Ok(OptionalNode::Leaf(self.alloc(Node {
                    span: token.span,
                    props: Props { anchor: None, tag: None },
                    content,
                })))
            }
            TokenKind::Anchor | TokenKind::Tag => self.begin_node_with_props(allow_indentless),
            _ => Ok(OptionalNode::None),
        }
    }

    #[cold]
    #[inline(never)]
    fn begin_node_with_props(&mut self, allow_indentless: bool) -> ParseResult<OptionalNode<'a>> {
        let props = self.parse_props()?;
        let token = *self.peek()?;
        match token.kind {
            TokenKind::Alias => {
                self.peeked = None;
                Err(Error::new(ErrorKind::DuplicatedNodeProperty, token.span))
            }
            TokenKind::Scalar(style, header_index) => {
                self.peeked = None;
                let content = self.build_scalar(style, header_index, token.span, token.multiline);
                Ok(OptionalNode::Leaf(self.alloc(finish_node(props, content))))
            }
            TokenKind::FlowSequenceStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: Some(self.alloc(props)),
                    start: token.span.start,
                    kind: ContainerKind::FlowSequence,
                }))
            }
            TokenKind::FlowMappingStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: Some(self.alloc(props)),
                    start: token.span.start,
                    kind: ContainerKind::FlowMapping,
                }))
            }
            TokenKind::BlockSequenceStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: Some(self.alloc(props)),
                    start: token.span.start,
                    kind: ContainerKind::Sequence,
                }))
            }
            TokenKind::BlockMappingStart => {
                self.peeked = None;
                Ok(OptionalNode::Container(ContainerStart {
                    props: Some(self.alloc(props)),
                    start: token.span.start,
                    kind: ContainerKind::BlockMapping,
                }))
            }
            TokenKind::BlockEntry if allow_indentless => {
                Ok(OptionalNode::Container(ContainerStart {
                    props: Some(self.alloc(props)),
                    start: token.span.start,
                    kind: ContainerKind::IndentlessSequence,
                }))
            }
            _ => {
                // Properties with no following content (e.g. `!!str : v`):
                // synthesize an empty plain scalar carrying the properties.
                let at =
                    props.anchor.map(|a| a.span.end).max(props.tag.map(|t| t.span.end)).unwrap();
                let content =
                    Content::Plain(self.alloc(Plain { span: Span::empty(at), multiline: false }));
                Ok(OptionalNode::Leaf(self.alloc(finish_node(props, content))))
            }
        }
    }

    #[inline]
    fn build_scalar(
        &self,
        style: ScalarStyle,
        header_index: Option<BlockHeaderIndex>,
        span: Span,
        multiline: bool,
    ) -> Content<'a> {
        match style {
            ScalarStyle::Plain => Content::Plain(self.alloc(Plain { span, multiline })),
            ScalarStyle::SingleQuoted => {
                Content::QuoteSingle(self.alloc(QuoteSingle { span, multiline }))
            }
            ScalarStyle::DoubleQuoted => {
                Content::QuoteDouble(self.alloc(QuoteDouble { span, multiline }))
            }
            ScalarStyle::Literal | ScalarStyle::Folded => {
                self.build_block_scalar(style, header_index, span)
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn build_block_scalar(
        &self,
        style: ScalarStyle,
        header_index: Option<BlockHeaderIndex>,
        span: Span,
    ) -> Content<'a> {
        let index = header_index.expect("block scalar token must carry a header index");
        let header = self.scanner.block_headers[index.get()];
        let node = BlockScalar {
            span,
            chomping: header.chomping,
            indent: header.indent,
            content_indent: header.content_indent,
            content_start: header.content_start,
            content_end: header.content_end,
        };
        if style == ScalarStyle::Literal {
            Content::BlockLiteral(self.alloc(node))
        } else {
            Content::BlockFolded(self.alloc(node))
        }
    }

    // ------------------------------------------------------------- containers

    fn start_frame(&self, start: ContainerStart<'a>) -> ActiveFrame<'a> {
        let kind = match start.kind {
            ContainerKind::Sequence => {
                ActiveKind::Sequence { children: Vec::new_in(&self.allocator), indentless: false }
            }
            ContainerKind::IndentlessSequence => {
                ActiveKind::Sequence { children: Vec::new_in(&self.allocator), indentless: true }
            }
            ContainerKind::BlockMapping => {
                ActiveKind::BlockMapping { children: Vec::new_in(&self.allocator) }
            }
            ContainerKind::FlowMapping => {
                ActiveKind::FlowMapping { children: Vec::new_in(&self.allocator) }
            }
            ContainerKind::FlowSequence => {
                ActiveKind::FlowSequence { children: Vec::new_in(&self.allocator) }
            }
        };
        ActiveFrame { props: start.props, start: start.start, kind }
    }

    #[inline]
    fn finish_frame_node(
        &self,
        props: Option<Box<'a, Props>>,
        content_span: Span,
        content: Content<'a>,
    ) -> Box<'a, Node<'a>> {
        let (span, props) = match props {
            Some(props) => {
                let props = *props;
                (Span::new(props.start().unwrap_or(content_span.start), content_span.end), props)
            }
            None => (content_span, Props { anchor: None, tag: None }),
        };
        self.alloc(Node { span, props, content })
    }

    /// Parse a container node iteratively over [`Parser::frames`] so
    /// arbitrarily deep nesting uses constant call-stack space.
    fn parse_container(&mut self, root: ContainerStart<'a>) -> ParseResult<Box<'a, Node<'a>>> {
        let mut frames = std::mem::replace(&mut self.frames, Vec::new_in(&self.allocator));
        debug_assert!(frames.is_empty());

        let result = self.run_container_loop(root, &mut frames);
        frames.clear();
        self.frames = frames;
        result
    }

    fn run_container_loop(
        &mut self,
        root: ContainerStart<'a>,
        frames: &mut Vec<'a, ParentFrame<'a>>,
    ) -> ParseResult<Box<'a, Node<'a>>> {
        let mut current = self.start_frame(root);

        'outer: loop {
            let completed = match current.kind {
                ActiveKind::Sequence { mut children, indentless } => loop {
                    match self.peek_kind()? {
                        TokenKind::BlockEnd if !indentless => {
                            self.peeked = None;
                            let span =
                                container_span(current.start, children.first(), children.last());
                            break self.finish_frame_node(
                                current.props,
                                span,
                                Content::Sequence(self.alloc(Sequence { span, children })),
                            );
                        }
                        TokenKind::BlockEntry => {
                            let entry_token = self.take_peeked();
                            match self.begin_optional_node(false)? {
                                OptionalNode::None => {
                                    children.push(SequenceItem {
                                        span: entry_token.span,
                                        content: None,
                                    });
                                }
                                OptionalNode::Leaf(node) => {
                                    children.push(SequenceItem {
                                        span: Span::new(entry_token.span.start, node.span.end),
                                        content: Some(node),
                                    });
                                }
                                OptionalNode::Container(child) => {
                                    frames.push(ParentFrame {
                                        props: current.props,
                                        start: current.start,
                                        kind: ParentKind::Sequence {
                                            children,
                                            entry_start: entry_token.span.start,
                                            indentless,
                                        },
                                    });
                                    current = self.start_frame(child);
                                    continue 'outer;
                                }
                            }
                        }
                        _ if indentless => {
                            let span =
                                container_span(current.start, children.first(), children.last());
                            break self.finish_frame_node(
                                current.props,
                                span,
                                Content::Sequence(self.alloc(Sequence { span, children })),
                            );
                        }
                        _ => return Err(self.unexpected_token_error("token in sequence")),
                    }
                },
                ActiveKind::BlockMapping { mut children } => loop {
                    match self.peek_kind()? {
                        TokenKind::BlockEnd => {
                            self.peeked = None;
                            let span =
                                container_span(current.start, children.first(), children.last());
                            break self.finish_frame_node(
                                current.props,
                                span,
                                Content::Mapping(self.alloc(Mapping { span, children })),
                            );
                        }
                        TokenKind::Key => {
                            let key_token = self.take_peeked();
                            let key = match self.parse_mapping_key(key_token)? {
                                KeyStep::Done(key) => key,
                                KeyStep::Container(child) => {
                                    frames.push(ParentFrame {
                                        props: current.props,
                                        start: current.start,
                                        kind: ParentKind::BlockMappingKey {
                                            children,
                                            key_start: key_token.span.start,
                                            explicit: !key_token.synthesized,
                                        },
                                    });
                                    current = self.start_frame(child);
                                    continue 'outer;
                                }
                            };
                            if let Some(child) = self.parse_mapping_value_into(
                                &mut children,
                                key,
                                Some(key_token.span.start),
                            )? {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::BlockMappingValue { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                        }
                        TokenKind::Value => {
                            let value_token = self.take_peeked();
                            if let Some(child) =
                                self.parse_value_after_token_into(&mut children, None, value_token)?
                            {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::BlockMappingValue { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                        }
                        _ => return Err(self.unexpected_token_error("token in mapping")),
                    }
                },
                ActiveKind::FlowMapping { mut children } => loop {
                    match self.peek_kind()? {
                        TokenKind::FlowMappingEnd => {
                            let end_token = self.take_peeked();
                            let span = if end_token.synthesized {
                                // Synthesized end of an implicit mapping.
                                container_span(current.start, children.first(), children.last())
                            } else {
                                Span::new(current.start, end_token.span.end)
                            };
                            break self.finish_frame_node(
                                current.props,
                                span,
                                Content::FlowMapping(self.alloc(FlowMapping { span, children })),
                            );
                        }
                        TokenKind::Key => {
                            let key_token = self.take_peeked();
                            let key = match self.parse_mapping_key(key_token)? {
                                KeyStep::Done(key) => key,
                                KeyStep::Container(child) => {
                                    frames.push(ParentFrame {
                                        props: current.props,
                                        start: current.start,
                                        kind: ParentKind::FlowMappingKey {
                                            children,
                                            key_start: key_token.span.start,
                                            explicit: !key_token.synthesized,
                                        },
                                    });
                                    current = self.start_frame(child);
                                    continue 'outer;
                                }
                            };
                            if let Some(child) = self.parse_mapping_value_into(
                                &mut children,
                                key,
                                Some(key_token.span.start),
                            )? {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowMappingValue { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                        }
                        TokenKind::Value => {
                            let value_token = self.take_peeked();
                            if let Some(child) =
                                self.parse_value_after_token_into(&mut children, None, value_token)?
                            {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowMappingValue { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                        }
                        _ => match self.begin_optional_node(false)? {
                            // A lone node in a flow mapping: `{a}` = `{a: null}`.
                            OptionalNode::Leaf(node) => {
                                children.push(build_lone_mapping_item(node));
                                self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                            }
                            OptionalNode::Container(child) => {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowMappingLoneNode { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            OptionalNode::None => {
                                return Err(self.unexpected_token_error("token in flow mapping"));
                            }
                        },
                    }
                },
                ActiveKind::FlowSequence { mut children } => loop {
                    match self.peek_kind()? {
                        TokenKind::FlowSequenceEnd => {
                            let end_token = self.take_peeked();
                            let span = Span::new(current.start, end_token.span.end);
                            break self.finish_frame_node(
                                current.props,
                                span,
                                Content::FlowSequence(self.alloc(FlowSequence { span, children })),
                            );
                        }
                        TokenKind::Key => {
                            // An explicit pair (`[? a: b]`).
                            let key_token = self.take_peeked();
                            let key = match self.parse_mapping_key(key_token)? {
                                KeyStep::Done(key) => key,
                                KeyStep::Container(child) => {
                                    frames.push(ParentFrame {
                                        props: current.props,
                                        start: current.start,
                                        kind: ParentKind::FlowSequenceKey {
                                            children,
                                            key_start: key_token.span.start,
                                            explicit: !key_token.synthesized,
                                            implicit: false,
                                        },
                                    });
                                    current = self.start_frame(child);
                                    continue 'outer;
                                }
                            };
                            if let Some(child) = self.parse_flow_seq_pair_value_into(
                                &mut children,
                                key,
                                Some(key_token.span.start),
                            )? {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowSequenceValue {
                                        children,
                                        implicit: false,
                                    },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                        }
                        // An implicit single pair (`[a: b]`) is surfaced by the
                        // scanner as a synthesized `FlowMappingStart` wrapper.
                        TokenKind::FlowMappingStart if self.peek()?.synthesized => {
                            self.peeked = None;
                            let key_token = self.eat(TokenKind::Key)?;
                            let key = if let Some(key_token) = key_token {
                                match self.parse_mapping_key(key_token)? {
                                    KeyStep::Done(key) => key,
                                    KeyStep::Container(child) => {
                                        frames.push(ParentFrame {
                                            props: current.props,
                                            start: current.start,
                                            kind: ParentKind::FlowSequenceKey {
                                                children,
                                                key_start: key_token.span.start,
                                                explicit: !key_token.synthesized,
                                                implicit: true,
                                            },
                                        });
                                        current = self.start_frame(child);
                                        continue 'outer;
                                    }
                                }
                            } else {
                                None
                            };
                            if let Some(child) = self.parse_flow_seq_pair_value_into(
                                &mut children,
                                key,
                                key_token.map(|t| t.span.start),
                            )? {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowSequenceValue {
                                        children,
                                        implicit: true,
                                    },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            if self.eat(TokenKind::FlowMappingEnd)?.is_none() {
                                return Err(self.flow_separator_error()?);
                            }
                            self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                        }
                        _ => match self.begin_optional_node(false)? {
                            OptionalNode::Leaf(node) => {
                                children.push(FlowSequenceEntry::Item(node));
                                self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                            }
                            OptionalNode::Container(child) => {
                                frames.push(ParentFrame {
                                    props: current.props,
                                    start: current.start,
                                    kind: ParentKind::FlowSequenceItem { children },
                                });
                                current = self.start_frame(child);
                                continue 'outer;
                            }
                            OptionalNode::None => {
                                return Err(self.expected_node_error());
                            }
                        },
                    }
                },
            };

            let Some(parent) = frames.pop() else {
                return Ok(completed);
            };

            current = match parent.kind {
                ParentKind::Sequence { mut children, entry_start, indentless } => {
                    children.push(SequenceItem {
                        span: Span::new(entry_start, completed.span.end),
                        content: Some(completed),
                    });
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::Sequence { children, indentless },
                    }
                }
                ParentKind::BlockMappingValue { mut children } => {
                    complete_mapping_value(children.last_mut().unwrap(), completed);
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::BlockMapping { children },
                    }
                }
                ParentKind::BlockMappingKey { mut children, key_start, explicit } => {
                    let key = Some(build_mapping_key(key_start, explicit, completed));
                    if let Some(child) =
                        self.parse_mapping_value_into(&mut children, key, Some(key_start))?
                    {
                        frames.push(ParentFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ParentKind::BlockMappingValue { children },
                        });
                        self.start_frame(child)
                    } else {
                        ActiveFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ActiveKind::BlockMapping { children },
                        }
                    }
                }
                ParentKind::FlowMappingValue { mut children } => {
                    complete_mapping_value(children.last_mut().unwrap(), completed);
                    self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::FlowMapping { children },
                    }
                }
                ParentKind::FlowMappingKey { mut children, key_start, explicit } => {
                    let key = Some(build_mapping_key(key_start, explicit, completed));
                    if let Some(child) =
                        self.parse_mapping_value_into(&mut children, key, Some(key_start))?
                    {
                        frames.push(ParentFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ParentKind::FlowMappingValue { children },
                        });
                        self.start_frame(child)
                    } else {
                        self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                        ActiveFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ActiveKind::FlowMapping { children },
                        }
                    }
                }
                ParentKind::FlowMappingLoneNode { mut children } => {
                    children.push(build_lone_mapping_item(completed));
                    self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::FlowMapping { children },
                    }
                }
                ParentKind::FlowSequenceItem { mut children } => {
                    children.push(FlowSequenceEntry::Item(completed));
                    self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::FlowSequence { children },
                    }
                }
                ParentKind::FlowSequenceValue { mut children, implicit } => {
                    let Some(FlowSequenceEntry::Pair(item)) = children.last_mut() else {
                        unreachable!("flow sequence value frame must have a pending pair");
                    };
                    complete_mapping_value(item, completed);
                    if implicit && self.eat(TokenKind::FlowMappingEnd)?.is_none() {
                        return Err(self.flow_separator_error()?);
                    }
                    self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                    ActiveFrame {
                        props: parent.props,
                        start: parent.start,
                        kind: ActiveKind::FlowSequence { children },
                    }
                }
                ParentKind::FlowSequenceKey { mut children, key_start, explicit, implicit } => {
                    let key = Some(build_mapping_key(key_start, explicit, completed));
                    if let Some(child) =
                        self.parse_flow_seq_pair_value_into(&mut children, key, Some(key_start))?
                    {
                        frames.push(ParentFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ParentKind::FlowSequenceValue { children, implicit },
                        });
                        self.start_frame(child)
                    } else {
                        if implicit && self.eat(TokenKind::FlowMappingEnd)?.is_none() {
                            return Err(self.flow_separator_error()?);
                        }
                        self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                        ActiveFrame {
                            props: parent.props,
                            start: parent.start,
                            kind: ActiveKind::FlowSequence { children },
                        }
                    }
                }
            };
        }
    }

    // --------------------------------------------------------- mapping items

    /// Parse the optional key node following an already-consumed `Key` token.
    #[inline]
    fn parse_mapping_key(&mut self, key_token: Token) -> ParseResult<KeyStep<'a>> {
        let explicit = !key_token.synthesized;
        match self.begin_optional_node(true)? {
            OptionalNode::None => {
                // A synthesized marker with no content leaves no trace in the
                // source: no key.
                Ok(KeyStep::Done(explicit.then_some(MappingKey {
                    span: key_token.span,
                    content: None,
                    explicit,
                })))
            }
            OptionalNode::Leaf(node) => {
                Ok(KeyStep::Done(Some(build_mapping_key(key_token.span.start, explicit, node))))
            }
            OptionalNode::Container(child) => Ok(KeyStep::Container(child)),
        }
    }

    /// Parse an optional `: value` after `key` and push the resulting (or
    /// placeholder) [`MappingItem`] into `children`.
    ///
    /// Returns `Ok(Some(child))` if the value is a container; in that case the
    /// last item in `children` holds `key` and stores `value_token.span.start`
    /// in `span.start` until [`complete_mapping_value`] finishes it.
    fn parse_mapping_value_into(
        &mut self,
        children: &mut Vec<'a, MappingItem<'a>>,
        key: Option<MappingKey<'a>>,
        key_token_start: Option<u32>,
    ) -> ParseResult<Option<ContainerStart<'a>>> {
        if let Some(value_token) = self.eat(TokenKind::Value)? {
            self.parse_value_after_token_into(children, key, value_token)
        } else {
            children.push(finish_mapping_item(key, None, key_token_start));
            Ok(None)
        }
    }

    #[inline]
    fn parse_value_after_token_into(
        &mut self,
        children: &mut Vec<'a, MappingItem<'a>>,
        key: Option<MappingKey<'a>>,
        value_token: Token,
    ) -> ParseResult<Option<ContainerStart<'a>>> {
        match self.begin_optional_node(true)? {
            OptionalNode::None => {
                let value = Some(MappingValue { span: value_token.span, content: None });
                children.push(finish_mapping_item(key, value, None));
                Ok(None)
            }
            OptionalNode::Leaf(node) => {
                let value = Some(MappingValue {
                    span: Span::new(value_token.span.start, node.span.end),
                    content: Some(node),
                });
                children.push(finish_mapping_item(key, value, None));
                Ok(None)
            }
            OptionalNode::Container(child) => {
                children.push(MappingItem {
                    span: Span::empty(value_token.span.start),
                    key,
                    value: None,
                });
                Ok(Some(child))
            }
        }
    }

    /// Same as [`Self::parse_mapping_value_into`], but appends a boxed
    /// [`FlowSequenceEntry::Pair`] to a flow sequence's children.
    fn parse_flow_seq_pair_value_into(
        &mut self,
        children: &mut Vec<'a, FlowSequenceEntry<'a>>,
        key: Option<MappingKey<'a>>,
        key_token_start: Option<u32>,
    ) -> ParseResult<Option<ContainerStart<'a>>> {
        if let Some(value_token) = self.eat(TokenKind::Value)? {
            match self.begin_optional_node(true)? {
                OptionalNode::None => {
                    let value = Some(MappingValue { span: value_token.span, content: None });
                    let item = finish_mapping_item(key, value, None);
                    children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                    Ok(None)
                }
                OptionalNode::Leaf(node) => {
                    let value = Some(MappingValue {
                        span: Span::new(value_token.span.start, node.span.end),
                        content: Some(node),
                    });
                    let item = finish_mapping_item(key, value, None);
                    children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                    Ok(None)
                }
                OptionalNode::Container(child) => {
                    let item =
                        MappingItem { span: Span::empty(value_token.span.start), key, value: None };
                    children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                    Ok(Some(child))
                }
            }
        } else {
            let item = finish_mapping_item(key, None, key_token_start);
            children.push(FlowSequenceEntry::Pair(self.alloc(item)));
            Ok(None)
        }
    }

    /// After a flow collection entry: consume the `,`, or leave the closing `end` token.
    /// Accepting anything else would read `{ b['c'].d }` as `{ b, ['c'], .d }`.
    fn expect_flow_separator(&mut self, end: TokenKind) -> ParseResult<()> {
        if self.eat(TokenKind::FlowEntry)?.is_none() && self.peek_kind()? != end {
            return Err(self.flow_separator_error()?);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn flow_separator_error(&mut self) -> ParseResult<Error> {
        let what = "token after a flow collection entry, expected `,` or the closing bracket";
        Ok(Error::new(ErrorKind::UnexpectedToken(what), self.peek()?.span))
    }

    #[cold]
    #[inline(never)]
    fn unexpected_token_error(&self, what: &'static str) -> Error {
        Error::new(ErrorKind::UnexpectedToken(what), self.peeked.expect("peeked token").span)
    }

    #[cold]
    #[inline(never)]
    fn expected_node_error(&self) -> Error {
        Error::new(ErrorKind::ExpectedNode, self.peeked.expect("peeked token").span)
    }
}

#[inline]
fn finish_node(props: Props, content: Content<'_>) -> Node<'_> {
    let content_span = content.span();
    let span = Span::new(props.start().unwrap_or(content_span.start), content_span.end);
    Node { span, props, content }
}

#[inline]
fn build_mapping_key<'a>(
    key_start: u32,
    explicit: bool,
    node: Box<'a, Node<'a>>,
) -> MappingKey<'a> {
    // An explicit key's span starts at the `?` indicator.
    let start = if explicit { key_start } else { node.span.start };
    let span = Span::new(start, node.span.end);
    MappingKey { span, content: Some(node), explicit }
}

#[inline]
fn build_lone_mapping_item<'a>(node: Box<'a, Node<'a>>) -> MappingItem<'a> {
    let span = node.span;
    MappingItem {
        span,
        key: Some(MappingKey { span, content: Some(node), explicit: false }),
        value: None,
    }
}

#[inline]
fn complete_mapping_value<'a>(item: &mut MappingItem<'a>, node: Box<'a, Node<'a>>) {
    let value_start = item.span.start;
    let value_end = node.span.end;
    item.value =
        Some(MappingValue { span: Span::new(value_start, value_end), content: Some(node) });
    let start = item.key.as_ref().map_or(value_start, |k| k.span.start);
    let end = item.key.as_ref().map_or(value_end, |k| k.span.end.max(value_end));
    item.span = Span::new(start, end);
}

#[inline]
fn finish_mapping_item<'a>(
    key: Option<MappingKey<'a>>,
    value: Option<MappingValue<'a>>,
    key_token_start: Option<u32>,
) -> MappingItem<'a> {
    // Entered at a `Key`/`Value` token, so a key, a value,
    // or at least a consumed key token (the degenerate all-empty case) exists.
    let start = key
        .as_ref()
        .map(|k| k.span.start)
        .or_else(|| value.as_ref().map(|v| v.span.start))
        .or(key_token_start)
        .expect("mapping item is entered at a Key or Value token");
    let end =
        value.as_ref().map(|v| v.span.end).max(key.as_ref().map(|k| k.span.end)).unwrap_or(start);
    MappingItem { span: Span::new(start, end), key, value }
}

/// Span of a container from its start offset and its first and last children
/// (children are in source order).
#[inline]
fn container_span<T: HasSpan>(start: u32, first: Option<&T>, last: Option<&T>) -> Span {
    let start_pos = first.map_or(start, |c| c.span().start.min(start));
    let end_pos = last.map_or(start, |c| c.span().end.max(start));
    Span::new(start_pos, end_pos)
}

/// Internal helper for [`container_span`].
trait HasSpan {
    fn span(&self) -> Span;
}

impl HasSpan for SequenceItem<'_> {
    #[inline]
    fn span(&self) -> Span {
        self.span
    }
}

impl HasSpan for MappingItem<'_> {
    #[inline]
    fn span(&self) -> Span {
        self.span
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
mod size_asserts {
    use super::{ActiveFrame, ContainerStart, OptionalNode, ParentFrame};

    #[test]
    fn frame_sizes() {
        assert_eq!(size_of::<ContainerStart>(), 16);
        assert_eq!(size_of::<OptionalNode>(), 16);
        assert_eq!(size_of::<ActiveFrame>(), 48);
        assert_eq!(size_of::<ParentFrame>(), 48);
    }
}
