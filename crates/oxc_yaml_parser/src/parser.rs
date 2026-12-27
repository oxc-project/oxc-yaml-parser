//! The parser: consumes scanner tokens and builds the AST.
//!
//! The scanner (libyaml-style) already synthesizes `Block*Start`/`BlockEnd`
//! and implicit `FlowMapping*` tokens, so this layer walks a well-structured
//! token stream with an explicit container stack (no input-dependent recursion).

use crate::{
    ast::*,
    error::{Error, ErrorKind},
    pos::Span,
    scanner::{ScalarStyle, Scanner, Token, TokenKind},
};
use oxc_allocator::{Allocator, Box, Vec};

type ParseResult<T> = Result<T, Error>;

pub struct Parser<'a> {
    allocator: &'a Allocator,
    source: &'a str,
    scanner: Scanner<'a>,
    peeked: Option<Token>,
    frames: std::vec::Vec<Frame<'a>>,
}

struct Frame<'a> {
    props: Props,
    start: Span,
    kind: FrameKind<'a>,
}

enum FrameKind<'a> {
    Sequence { children: Vec<'a, SequenceItem<'a>>, indentless: bool, entry_start: u32 },
    BlockMapping { children: Vec<'a, MappingItem<'a>>, pending: Option<MappingPending<'a>> },
    FlowMapping { children: Vec<'a, MappingItem<'a>>, pending: FlowMappingPending<'a> },
    FlowSequence { children: Vec<'a, FlowSequenceEntry<'a>>, pending: FlowSequencePending<'a> },
}

enum MappingPending<'a> {
    Key { key_start: u32, explicit: bool },
    Value { key: Option<MappingKey<'a>>, value_start: u32 },
}

enum FlowMappingPending<'a> {
    None,
    Pair(MappingPending<'a>),
    LoneNode,
}

enum FlowSequencePending<'a> {
    None,
    Item,
    Pair { pair: MappingPending<'a>, implicit: bool },
}

enum OptionalNode<'a> {
    None,
    Leaf(Node<'a>),
    Container,
}

enum MappingItemStep<'a> {
    Done(MappingItem<'a>),
    Pending(MappingPending<'a>),
}

impl<'a> Parser<'a> {
    pub fn new(allocator: &'a Allocator, source: &'a str) -> Self {
        Self {
            allocator,
            source,
            scanner: Scanner::new(allocator, source),
            peeked: None,
            frames: std::vec::Vec::new(),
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
            if self.peek()?.kind == TokenKind::StreamEnd {
                break;
            }
            children.push(self.parse_document()?);
        }

        // The scanner collected comments directly in the arena; move them out.
        let comments = std::mem::replace(&mut self.scanner.comments, Vec::new_in(&self.allocator));

        Ok(Root { span: Span::new(0, source_len), children, comments })
    }

    // ---------------------------------------------------------------- tokens

    fn next(&mut self) -> ParseResult<Token> {
        if let Some(t) = self.peeked.take() {
            return Ok(t);
        }
        self.scanner.next_token()?.ok_or_else(|| {
            Error::point(ErrorKind::UnexpectedEof, self.source.len().saturating_sub(1))
        })
    }

    fn peek(&mut self) -> ParseResult<&Token> {
        if self.peeked.is_none() {
            self.peeked = Some(self.next()?);
        }
        Ok(self.peeked.as_ref().unwrap())
    }

    fn peek_kind(&mut self) -> ParseResult<TokenKind> {
        Ok(self.peek()?.kind)
    }

    fn eat(&mut self, kind: TokenKind) -> ParseResult<Option<Token>> {
        if self.peek()?.kind == kind {
            return Ok(Some(self.next()?));
        }
        Ok(None)
    }

    fn alloc<T>(&self, value: T) -> Box<'a, T> {
        Box::new_in(value, &self.allocator)
    }

    /// Parse a document body node if the next token can start one, else `None`.
    fn parse_optional_node(&mut self) -> ParseResult<Option<Box<'a, Node<'a>>>> {
        if self.peek_kind()?.starts_node() {
            let node = self.parse_node()?;
            Ok(Some(self.alloc(node)))
        } else {
            Ok(None)
        }
    }

    // -------------------------------------------------------------- documents

    fn parse_document(&mut self) -> ParseResult<Document<'a>> {
        let head_start = self.peek()?.span.start;
        let mut directives = Vec::new_in(&self.allocator);
        while self.peek_kind()? == TokenKind::Directive {
            let token = self.next()?;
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

    fn parse_props(&mut self) -> ParseResult<Props> {
        let mut props = Props { anchor: None, tag: None };
        loop {
            match self.peek_kind()? {
                TokenKind::Anchor => {
                    let token = self.next()?;
                    if props.anchor.is_some() {
                        return Err(Error::new(ErrorKind::DuplicatedNodeProperty, token.span));
                    }
                    props.anchor = Some(Anchor { span: token.span });
                }
                TokenKind::Tag => {
                    let token = self.next()?;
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

    /// Parse a full node: properties, then the content they apply to.
    /// The node span covers both, so child spans always nest inside it.
    ///
    /// Runs iteratively over an explicit container stack so arbitrarily deep
    /// nesting uses constant call-stack space.
    fn parse_node(&mut self) -> ParseResult<Node<'a>> {
        debug_assert!(self.frames.is_empty());
        let mut next_frame = None;
        if let Some(node) = self.begin_node(false, &mut next_frame)? {
            return Ok(node);
        }

        let mut frames = std::mem::take(&mut self.frames);
        frames.push(next_frame.take().unwrap());

        let result = loop {
            let Some(span) = self.step_frame(frames.last_mut().unwrap(), &mut next_frame)? else {
                frames.push(next_frame.take().unwrap());
                continue;
            };

            let frame = frames.pop().unwrap();
            let completed = self.finish_frame(frame, span);

            let Some(parent) = frames.last_mut() else {
                break completed;
            };
            if self.deliver_to_frame(parent, completed, &mut next_frame)? {
                frames.push(next_frame.take().unwrap());
            }
        };

        self.frames = frames;
        Ok(result)
    }

    /// Start parsing a node if the next token can start one, else `None`.
    /// `allow_indentless` also accepts a bare `BlockEntry`
    /// (an indentless sequence — only valid in mapping key/value position).
    fn begin_optional_node(
        &mut self,
        allow_indentless: bool,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<OptionalNode<'a>> {
        let kind = self.peek_kind()?;
        let starts =
            if allow_indentless { kind.starts_mapping_entry_node() } else { kind.starts_node() };
        if !starts {
            return Ok(OptionalNode::None);
        }
        match self.begin_node(allow_indentless, next_frame)? {
            Some(node) => Ok(OptionalNode::Leaf(node)),
            None => Ok(OptionalNode::Container),
        }
    }

    /// Parse a node's properties and either complete a leaf node inline
    /// (`Ok(Some(node))`) or store a container [`Frame`] in `next_frame`
    /// (`Ok(None)`).
    ///
    /// `allow_indentless`: whether a bare `BlockEntry` after the props starts
    /// an indentless sequence. Only mapping key/value position allows one
    /// (YAML `seq-spaces`); in sequence-item position `- !!tag\n- next` is an
    /// empty tagged node followed by the parent's next entry.
    fn begin_node(
        &mut self,
        allow_indentless: bool,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<Option<Node<'a>>> {
        let props = self.parse_props()?;
        let token = *self.peek()?;
        match token.kind {
            TokenKind::Alias => {
                self.next()?;
                if props.anchor.is_some() || props.tag.is_some() {
                    return Err(Error::new(ErrorKind::DuplicatedNodeProperty, token.span));
                }
                let content = Content::Alias(self.alloc(Alias { span: token.span }));
                Ok(Some(finish_node(props, content)))
            }
            TokenKind::Scalar(style, header_index) => {
                self.next()?;
                let content = self.build_scalar(style, header_index, token.span, token.multiline);
                Ok(Some(finish_node(props, content)))
            }
            TokenKind::FlowSequenceStart => {
                let start_token = self.next()?;
                *next_frame = Some(Frame {
                    props,
                    start: start_token.span,
                    kind: FrameKind::FlowSequence {
                        children: Vec::new_in(&self.allocator),
                        pending: FlowSequencePending::None,
                    },
                });
                Ok(None)
            }
            TokenKind::FlowMappingStart => {
                let start_token = self.next()?;
                *next_frame = Some(Frame {
                    props,
                    start: start_token.span,
                    kind: FrameKind::FlowMapping {
                        children: Vec::new_in(&self.allocator),
                        pending: FlowMappingPending::None,
                    },
                });
                Ok(None)
            }
            TokenKind::BlockSequenceStart => {
                let start_token = self.next()?;
                *next_frame = Some(Frame {
                    props,
                    start: start_token.span,
                    kind: FrameKind::Sequence {
                        children: Vec::new_in(&self.allocator),
                        indentless: false,
                        entry_start: 0,
                    },
                });
                Ok(None)
            }
            TokenKind::BlockMappingStart => {
                let start_token = self.next()?;
                *next_frame = Some(Frame {
                    props,
                    start: start_token.span,
                    kind: FrameKind::BlockMapping {
                        children: Vec::new_in(&self.allocator),
                        pending: None,
                    },
                });
                Ok(None)
            }
            // A `BlockEntry` with no preceding `BlockSequenceStart` is an
            // indentless sequence (a sequence at the same indentation as its
            // parent mapping key: `key:\n- a`). Outside key/value position it
            // falls through to the empty-node synthesis below.
            TokenKind::BlockEntry if allow_indentless => {
                *next_frame = Some(Frame {
                    props,
                    start: Span::empty(token.span.start),
                    kind: FrameKind::Sequence {
                        children: Vec::new_in(&self.allocator),
                        indentless: true,
                        entry_start: 0,
                    },
                });
                Ok(None)
            }
            _ => {
                // Properties with no following content (e.g. `!!str : v`):
                // synthesize an empty plain scalar carrying the properties.
                if props.anchor.is_some() || props.tag.is_some() {
                    let at = props
                        .anchor
                        .map(|a| a.span.end)
                        .max(props.tag.map(|t| t.span.end))
                        .unwrap();
                    let content = Content::Plain(
                        self.alloc(Plain { span: Span::empty(at), multiline: false }),
                    );
                    return Ok(Some(finish_node(props, content)));
                }
                Err(Error::new(ErrorKind::ExpectedNode, token.span))
            }
        }
    }

    fn build_scalar(
        &self,
        style: ScalarStyle,
        header_index: Option<crate::scanner::BlockHeaderIndex>,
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
        }
    }

    // ------------------------------------------------------------- containers

    /// Advance the container on top of the stack until it either finishes
    /// (`Ok(Some(span))`) or descends into a nested container stored in
    /// `next_frame` (`Ok(None)`).
    fn step_frame(
        &mut self,
        frame: &mut Frame<'a>,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<Option<Span>> {
        let start = frame.start;
        match &mut frame.kind {
            FrameKind::Sequence { children, indentless, entry_start } => loop {
                match self.peek_kind()? {
                    TokenKind::BlockEnd if !*indentless => {
                        self.next()?;
                        return Ok(Some(container_span(start, children.first(), children.last())));
                    }
                    TokenKind::BlockEntry => {
                        let entry_token = self.next()?;
                        match self.begin_optional_node(false, next_frame)? {
                            OptionalNode::None => {
                                children
                                    .push(SequenceItem { span: entry_token.span, content: None });
                            }
                            OptionalNode::Leaf(node) => {
                                children.push(SequenceItem {
                                    span: Span::new(entry_token.span.start, node.span.end),
                                    content: Some(self.alloc(node)),
                                });
                            }
                            OptionalNode::Container => {
                                *entry_start = entry_token.span.start;
                                return Ok(None);
                            }
                        }
                    }
                    _ if *indentless => {
                        return Ok(Some(container_span(start, children.first(), children.last())));
                    }
                    _ => {
                        let span = self.peek()?.span;
                        return Err(Error::new(
                            ErrorKind::UnexpectedToken("token in sequence"),
                            span,
                        ));
                    }
                }
            },
            FrameKind::BlockMapping { children, pending } => loop {
                match self.peek_kind()? {
                    TokenKind::BlockEnd => {
                        self.next()?;
                        return Ok(Some(container_span(start, children.first(), children.last())));
                    }
                    TokenKind::Key | TokenKind::Value => {
                        match self.begin_mapping_item(next_frame)? {
                            MappingItemStep::Done(item) => children.push(item),
                            MappingItemStep::Pending(pair) => {
                                *pending = Some(pair);
                                return Ok(None);
                            }
                        }
                    }
                    _ => {
                        let span = self.peek()?.span;
                        return Err(Error::new(
                            ErrorKind::UnexpectedToken("token in mapping"),
                            span,
                        ));
                    }
                }
            },
            FrameKind::FlowMapping { children, pending } => loop {
                match self.peek_kind()? {
                    TokenKind::FlowMappingEnd => {
                        let end_token = self.next()?;
                        let span = if end_token.synthesized {
                            // Synthesized end of an implicit mapping.
                            container_span(start, children.first(), children.last())
                        } else {
                            Span::new(start.start, end_token.span.end)
                        };
                        return Ok(Some(span));
                    }
                    TokenKind::Key | TokenKind::Value => {
                        match self.begin_mapping_item(next_frame)? {
                            MappingItemStep::Done(item) => {
                                children.push(item);
                                self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                            }
                            MappingItemStep::Pending(pair) => {
                                *pending = FlowMappingPending::Pair(pair);
                                return Ok(None);
                            }
                        }
                    }
                    kind if kind.starts_node() => {
                        // A lone node in a flow mapping: `{a}` = `{a: null}`.
                        if let Some(node) = self.begin_node(false, next_frame)? {
                            children.push(self.build_lone_mapping_item(node));
                            self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                        } else {
                            *pending = FlowMappingPending::LoneNode;
                            return Ok(None);
                        }
                    }
                    _ => {
                        let span = self.peek()?.span;
                        return Err(Error::new(
                            ErrorKind::UnexpectedToken("token in flow mapping"),
                            span,
                        ));
                    }
                }
            },
            FrameKind::FlowSequence { children, pending } => loop {
                match self.peek_kind()? {
                    TokenKind::FlowSequenceEnd => {
                        let end_token = self.next()?;
                        return Ok(Some(Span::new(start.start, end_token.span.end)));
                    }
                    TokenKind::Key => {
                        // An explicit pair (`[? a: b]`).
                        match self.begin_mapping_item(next_frame)? {
                            MappingItemStep::Done(item) => {
                                children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                                self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                            }
                            MappingItemStep::Pending(pair) => {
                                *pending = FlowSequencePending::Pair { pair, implicit: false };
                                return Ok(None);
                            }
                        }
                    }
                    // An implicit single pair (`[a: b]`) is surfaced by the
                    // scanner as a synthesized `FlowMappingStart` wrapper.
                    TokenKind::FlowMappingStart if self.peek()?.synthesized => {
                        self.next()?;
                        match self.begin_mapping_item(next_frame)? {
                            MappingItemStep::Done(item) => {
                                if self.eat(TokenKind::FlowMappingEnd)?.is_none() {
                                    return Err(self.flow_separator_error()?);
                                }
                                children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                                self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                            }
                            MappingItemStep::Pending(pair) => {
                                *pending = FlowSequencePending::Pair { pair, implicit: true };
                                return Ok(None);
                            }
                        }
                    }
                    _ => {
                        if let Some(node) = self.begin_node(false, next_frame)? {
                            children.push(FlowSequenceEntry::Item(self.alloc(node)));
                            self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                        } else {
                            *pending = FlowSequencePending::Item;
                            return Ok(None);
                        }
                    }
                }
            },
        }
    }

    /// Wrap a completed container [`Frame`] and its computed span into a [`Node`].
    fn finish_frame(&self, frame: Frame<'a>, span: Span) -> Node<'a> {
        let content = match frame.kind {
            FrameKind::Sequence { children, .. } => {
                Content::Sequence(self.alloc(Sequence { span, children }))
            }
            FrameKind::BlockMapping { children, .. } => {
                Content::Mapping(self.alloc(Mapping { span, children }))
            }
            FrameKind::FlowMapping { children, .. } => {
                Content::FlowMapping(self.alloc(FlowMapping { span, children }))
            }
            FrameKind::FlowSequence { children, .. } => {
                Content::FlowSequence(self.alloc(FlowSequence { span, children }))
            }
        };
        finish_node(frame.props, content)
    }

    /// Deliver a completed child [`Node`] to its waiting parent [`Frame`].
    /// Returns `Ok(true)` when resuming a mapping key immediately descends
    /// into a container value stored in `next_frame`.
    fn deliver_to_frame(
        &mut self,
        parent: &mut Frame<'a>,
        node: Node<'a>,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<bool> {
        match &mut parent.kind {
            FrameKind::Sequence { children, entry_start, .. } => {
                children.push(SequenceItem {
                    span: Span::new(*entry_start, node.span.end),
                    content: Some(self.alloc(node)),
                });
                Ok(false)
            }
            FrameKind::BlockMapping { children, pending } => {
                let pair = pending.take().expect("block mapping frame must have a pending child");
                match self.resume_mapping_pending(pair, node, next_frame)? {
                    MappingItemStep::Done(item) => {
                        children.push(item);
                        Ok(false)
                    }
                    MappingItemStep::Pending(next_pair) => {
                        *pending = Some(next_pair);
                        Ok(true)
                    }
                }
            }
            FrameKind::FlowMapping { children, pending } => {
                match std::mem::replace(pending, FlowMappingPending::None) {
                    FlowMappingPending::Pair(pair) => {
                        match self.resume_mapping_pending(pair, node, next_frame)? {
                            MappingItemStep::Done(item) => {
                                children.push(item);
                                self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                                Ok(false)
                            }
                            MappingItemStep::Pending(next_pair) => {
                                *pending = FlowMappingPending::Pair(next_pair);
                                Ok(true)
                            }
                        }
                    }
                    FlowMappingPending::LoneNode => {
                        children.push(self.build_lone_mapping_item(node));
                        self.expect_flow_separator(TokenKind::FlowMappingEnd)?;
                        Ok(false)
                    }
                    FlowMappingPending::None => {
                        unreachable!("flow mapping frame must have a pending child")
                    }
                }
            }
            FrameKind::FlowSequence { children, pending } => {
                match std::mem::replace(pending, FlowSequencePending::None) {
                    FlowSequencePending::Item => {
                        children.push(FlowSequenceEntry::Item(self.alloc(node)));
                        self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                        Ok(false)
                    }
                    FlowSequencePending::Pair { pair, implicit } => {
                        match self.resume_mapping_pending(pair, node, next_frame)? {
                            MappingItemStep::Done(item) => {
                                if implicit && self.eat(TokenKind::FlowMappingEnd)?.is_none() {
                                    return Err(self.flow_separator_error()?);
                                }
                                children.push(FlowSequenceEntry::Pair(self.alloc(item)));
                                self.expect_flow_separator(TokenKind::FlowSequenceEnd)?;
                                Ok(false)
                            }
                            MappingItemStep::Pending(next_pair) => {
                                *pending = FlowSequencePending::Pair { pair: next_pair, implicit };
                                Ok(true)
                            }
                        }
                    }
                    FlowSequencePending::None => {
                        unreachable!("flow sequence frame must have a pending child")
                    }
                }
            }
        }
    }

    // --------------------------------------------------------- mapping items

    /// Begin parsing one `key: value` pair (block or flow; the token structure
    /// is the same). The cursor must be at a `Key` or `Value` token.
    fn begin_mapping_item(
        &mut self,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<MappingItemStep<'a>> {
        // A real `Key` token is always a literal `?`; a synthesized one is
        // the scanner's retroactive marker for an implicit `key:`.
        let key_token = self.eat(TokenKind::Key)?;
        let key = if let Some(key_token) = key_token {
            let explicit = !key_token.synthesized;
            match self.begin_optional_node(true, next_frame)? {
                OptionalNode::None => {
                    // A synthesized marker with no content leaves no trace in the
                    // source: no key.
                    explicit.then_some(MappingKey { span: key_token.span, content: None, explicit })
                }
                OptionalNode::Leaf(node) => {
                    Some(self.build_mapping_key(key_token.span.start, explicit, node))
                }
                OptionalNode::Container => {
                    return Ok(MappingItemStep::Pending(MappingPending::Key {
                        key_start: key_token.span.start,
                        explicit,
                    }));
                }
            }
        } else {
            None
        };

        self.continue_mapping_item_value(key, key_token.map(|t| t.span.start), next_frame)
    }

    fn continue_mapping_item_value(
        &mut self,
        key: Option<MappingKey<'a>>,
        key_token_start: Option<u32>,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<MappingItemStep<'a>> {
        // The `Value` token is always the literal `:`; the value span starts there.
        let value = if let Some(value_token) = self.eat(TokenKind::Value)? {
            match self.begin_optional_node(true, next_frame)? {
                OptionalNode::None => Some(MappingValue { span: value_token.span, content: None }),
                OptionalNode::Leaf(node) => Some(MappingValue {
                    span: Span::new(value_token.span.start, node.span.end),
                    content: Some(self.alloc(node)),
                }),
                OptionalNode::Container => {
                    return Ok(MappingItemStep::Pending(MappingPending::Value {
                        key,
                        value_start: value_token.span.start,
                    }));
                }
            }
        } else {
            None
        };

        Ok(MappingItemStep::Done(finish_mapping_item(key, value, key_token_start)))
    }

    fn resume_mapping_pending(
        &mut self,
        pending: MappingPending<'a>,
        node: Node<'a>,
        next_frame: &mut Option<Frame<'a>>,
    ) -> ParseResult<MappingItemStep<'a>> {
        match pending {
            MappingPending::Key { key_start, explicit } => {
                let key = Some(self.build_mapping_key(key_start, explicit, node));
                self.continue_mapping_item_value(key, Some(key_start), next_frame)
            }
            MappingPending::Value { key, value_start } => {
                let value = Some(MappingValue {
                    span: Span::new(value_start, node.span.end),
                    content: Some(self.alloc(node)),
                });
                Ok(MappingItemStep::Done(finish_mapping_item(key, value, None)))
            }
        }
    }

    fn build_mapping_key(&self, key_start: u32, explicit: bool, node: Node<'a>) -> MappingKey<'a> {
        // An explicit key's span starts at the `?` indicator.
        let start = if explicit { key_start } else { node.span.start };
        let span = Span::new(start, node.span.end);
        MappingKey { span, content: Some(self.alloc(node)), explicit }
    }

    fn build_lone_mapping_item(&self, node: Node<'a>) -> MappingItem<'a> {
        let span = node.span;
        MappingItem {
            span,
            key: Some(MappingKey { span, content: Some(self.alloc(node)), explicit: false }),
            value: None,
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

    fn flow_separator_error(&mut self) -> ParseResult<Error> {
        let what = "token after a flow collection entry, expected `,` or the closing bracket";
        Ok(Error::new(ErrorKind::UnexpectedToken(what), self.peek()?.span))
    }
}

fn finish_node(props: Props, content: Content<'_>) -> Node<'_> {
    let content_span = content.span();
    let span = Span::new(props.start().unwrap_or(content_span.start), content_span.end);
    Node { span, props, content }
}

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

/// Span of a container from its (possibly empty) start token and its first and
/// last children (children are in source order).
fn container_span<T: HasSpan>(start: Span, first: Option<&T>, last: Option<&T>) -> Span {
    let start_pos = first.map_or(start.start, |c| c.span().start.min(start.start));
    let end_pos = last.map_or(start.end, |c| c.span().end.max(start.end));
    Span::new(start_pos, end_pos)
}

/// Internal helper for [`container_span`].
trait HasSpan {
    fn span(&self) -> Span;
}

impl HasSpan for SequenceItem<'_> {
    fn span(&self) -> Span {
        self.span
    }
}

impl HasSpan for MappingItem<'_> {
    fn span(&self) -> Span {
        self.span
    }
}
