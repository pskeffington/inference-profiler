import re

TOKEN_RE = re.compile(r'''
 (?P<ws>\s+)
|(?P<comment>//[^\n]*|/\*.*?\*/)
|(?P<rawstr>b?r(?P<h>\#*)".*?"(?P=h))
|(?P<bytestr>b"(?:[^"\\]|\\.)*")
|(?P<str>"(?:[^"\\]|\\.)*")
|(?P<bytechar>b'(?:[^'\\]|\\(?:x[0-9a-fA-F]{2}|.))')
|(?P<char>'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|[^xu]))')
|(?P<life>'[A-Za-z_][A-Za-z0-9_]*)
|(?P<float>\d[\d_]*\.\d[\d_]*(?:[eE][+-]?\d[\d_]*)?(?:f32|f64)?|\d[\d_]*(?:[eE][+-]?\d+)(?:f32|f64)?|\d[\d_]*(?:f32|f64)|\d[\d_]*\.(?![\.\w]))
|(?P<int>(?:0x[0-9a-fA-F_]+?|0b[01_]+|0o[0-7_]+|\d[\d_]*)(?:[ui](?:8|16|32|64|128|size))?(?![0-9A-Za-z_]))
|(?P<id>[A-Za-z_][A-Za-z0-9_]*)
|(?P<op><<=|>>=|\.\.\.|\.\.=|::|->|=>|==|!=|<=|>=|&&|\|\||\+=|-=|\*=|/=|%=|\^=|\|=|&=|<<|>>|\.\.|[-+*/%^!&|=<>@.,;:\#$?~(){}\[\]])
''', re.X | re.S)

KEYWORDS = set('as break const continue crate else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while dyn async await'.split())


class RustError(Exception):
    pass


class Tok:
    __slots__ = ('t', 'v', 'line', 'sp')

    def __init__(self, t, v, line, sp=False):
        self.t, self.v, self.line, self.sp = t, v, line, sp

    def __repr__(self):
        return f'{self.v!r}@{self.line}'


class N:
    def __init__(self, k, line, **kw):
        self.k = k
        self.line = line
        self.__dict__.update(kw)

    def __repr__(self):
        return f'<{self.k}@{self.line}>'


def lex(src, name):
    out, pos, line = [], 0, 1
    spaced = True
    while pos < len(src):
        m = TOKEN_RE.match(src, pos)
        if not m:
            raise RustError(f'{name}:{line}: lex error near {src[pos:pos+30]!r}')
        kind, text = m.lastgroup, m.group()
        if kind == 'h':
            kind = 'rawstr'
        if kind == 'comment':
            raise RustError(f'{name}:{line}: comment present')
        if kind != 'ws':
            out.append(Tok(kind, text, line, spaced))
            spaced = False
        else:
            spaced = True
        line += text.count('\n')
        pos = m.end()
    return out


ESC = {'n': '\n', 'r': '\r', 't': '\t', '\\': '\\', '0': '\0', "'": "'", '"': '"'}


def unescape(body):
    out, i = [], 0
    while i < len(body):
        c = body[i]
        if c != '\\':
            out.append(c)
            i += 1
            continue
        d = body[i + 1]
        if d == '\n':
            i += 2
            while i < len(body) and body[i] in ' \t\n\r':
                i += 1
        elif d == 'x':
            out.append(chr(int(body[i + 2:i + 4], 16)))
            i += 4
        elif d == 'u':
            e = body.index('}', i)
            out.append(chr(int(body[i + 3:e].replace('_', ''), 16)))
            i = e + 1
        else:
            if d not in ESC:
                raise RustError(f'bad escape \\{d}')
            out.append(ESC[d])
            i += 2
    return ''.join(out)


FMT_MACROS = {'format', 'println', 'eprintln', 'print', 'eprint', 'write', 'writeln', 'panic', 'unreachable', 'todo'}
OPEN = {'(': ')', '[': ']', '{': '}'}


class Parser:
    def __init__(self, toks, name, macros=None):
        self.toks, self.i, self.name = list(toks), 0, name
        self.macros = macros if macros is not None else {}

    def err(self, msg):
        t = self.toks[self.i] if self.i < len(self.toks) else self.toks[-1] if self.toks else Tok('', 'EOF', 0)
        raise RustError(f'{self.name}:{t.line}: {msg}, found {t.v!r}')

    @property
    def tok(self):
        return self.toks[self.i] if self.i < len(self.toks) else Tok('eof', '', self.toks[-1].line if self.toks else 0)

    def peek(self, k=1):
        return self.toks[self.i + k] if self.i + k < len(self.toks) else Tok('eof', '', 0)

    def at(self, v):
        t = self.tok
        return t.v == v and t.t in ('op', 'id')

    def eat(self, v):
        if self.at(v):
            self.i += 1
            return True
        return False

    def split_op(self, first):
        t = self.tok
        if t.t == 'op' and len(t.v) > 1 and t.v.startswith(first):
            self.toks[self.i:self.i + 1] = [Tok('op', first, t.line, t.sp), Tok('op', t.v[len(first):], t.line)]

    def expect(self, v):
        if not self.at(v):
            self.split_op(v)
        if not self.eat(v):
            self.err(f'expected {v!r}')

    def ident(self):
        t = self.tok
        if t.t != 'id' or t.v in KEYWORDS - {'self', 'Self', 'super', 'crate'}:
            self.err('expected identifier')
        self.i += 1
        return t.v

    def attrs(self):
        out = []
        while self.at('#'):
            self.i += 1
            self.eat('!')
            out.append([t.v for t in self.group()])
        return out

    def group(self):
        o = self.tok.v
        if o not in OPEN:
            self.err('expected delimiter')
        depth, start = 0, self.i
        while True:
            v = self.tok
            if v.t == 'eof':
                self.err('unbalanced')
            if v.t == 'op' and v.v in '([{':
                depth += 1
            elif v.t == 'op' and v.v in ')]}':
                depth -= 1
            self.i += 1
            if depth == 0:
                return self.toks[start + 1:self.i - 1]

    def file(self):
        items = []
        while self.tok.t != 'eof':
            items += self.item()
        return items

    def item(self):
        attrs = self.attrs()
        line = self.tok.line
        vis = None
        if self.eat('pub'):
            vis = 'pub'
            if self.at('(') and self.peek().v in ('crate', 'super', 'self'):
                vis = 'crate'
                self.group()
        t = self.tok.v
        if t == 'use':
            self.i += 1
            tree = self.use_tree([])
            self.expect(';')
            return [N('Use', line, tree=tree, vis=vis, attrs=attrs)]
        if t == 'mod':
            self.i += 1
            name = self.ident()
            if self.eat(';'):
                return [N('Mod', line, name=name, items=None, vis=vis, attrs=attrs)]
            self.expect('{')
            items = []
            while not self.eat('}'):
                items += self.item()
            return [N('Mod', line, name=name, items=items, vis=vis, attrs=attrs)]
        if t == 'struct':
            return [self.struct(vis, attrs)]
        if t == 'enum':
            return [self.enum(vis, attrs)]
        if t == 'type':
            self.i += 1
            name = self.ident()
            g = self.generics()
            ty = None
            if self.eat(':'):
                self.bounds()
            if self.eat('='):
                ty = self.type()
            self.expect(';')
            return [N('Alias', line, name=name, generics=g, ty=ty, vis=vis, attrs=attrs)]
        if t in ('const', 'static') and not (t == 'const' and self.peek().v in ('fn', 'unsafe')):
            self.i += 1
            self.eat('mut')
            name = self.ident()
            self.expect(':')
            ty = self.type()
            val = self.expr() if self.eat('=') else None
            self.expect(';')
            return [N('Const', line, name=name, ty=ty, value=val, vis=vis, attrs=attrs)]
        if t == 'trait':
            self.i += 1
            name = self.ident()
            g = self.generics()
            sup = self.bounds() if self.eat(':') else []
            self.where(g)
            items = self.body_items()
            return [N('Trait', line, name=name, generics=g, supers=sup, items=items, vis=vis, attrs=attrs)]
        if t == 'impl' or (t == 'unsafe' and self.peek().v == 'impl'):
            self.eat('unsafe')
            self.i += 1
            g = self.generics()
            ty = self.type()
            trait = None
            if self.eat('for'):
                trait, ty = ty, self.type()
            self.where(g)
            items = self.body_items()
            return [N('Impl', line, generics=g, trait=trait, self_ty=ty, items=items, attrs=attrs)]
        if t == 'extern' and self.peek(2).v == '{' or (t == 'extern' and self.peek().v == '{'):
            self.i += 2 if self.peek().t == 'str' else 1
            items = [self.fn(None, []) if False else x for x in self.extern_items()]
            return [N('Extern', line, items=items, attrs=attrs)]
        if t == 'macro_rules':
            self.i += 1
            self.expect('!')
            name = self.ident()
            body = self.group()
            self.eat(';')
            self.macros[name] = parse_macro_rules(body, self.name)
            return [N('MacroDef', line, name=name, attrs=attrs)]
        if self.tok.t == 'id' and self.peek().v == '!' and self.tok.v in self.macros:
            name = self.ident()
            self.expect('!')
            body = self.group()
            self.eat(';')
            toks = expand(self.macros[name], body, self.name, name)
            sub = Parser(toks, self.name, self.macros)
            out = sub.file()
            for x in out:
                x.expanded = name
            return out + [N('MacroUse', line, name=name, attrs=[])]
        return [self.fn(vis, attrs)]

    def extern_items(self):
        self.expect('{')
        out = []
        while not self.eat('}'):
            attrs = self.attrs()
            vis = 'pub' if self.eat('pub') else None
            f = self.fn(vis, attrs)
            f.extern = True
            f.unsafe = True
            out.append(f)
        return out

    def body_items(self):
        self.expect('{')
        out = []
        while not self.eat('}'):
            out += self.item()
        return out

    def use_tree(self, prefix):
        out = []
        self.eat('::')
        if self.at('{'):
            self.i += 1
            while not self.eat('}'):
                out += self.use_tree(prefix)
                if not self.eat(','):
                    self.expect('}')
                    break
            return out
        if self.eat('*'):
            return [(prefix, '*', self.tok.line)]
        line = self.tok.line
        seg = self.ident()
        if self.eat('::'):
            return self.use_tree(prefix + [seg])
        alias = seg
        if self.eat('as'):
            alias = self.ident()
        if seg == 'self':
            return [(prefix, alias if alias != 'self' else prefix[-1], line)]
        return [(prefix + [seg], alias, line)]

    def generics(self):
        g = N('Generics', self.tok.line, params=[], lifes=[], bounds=[])
        if not self.eat('<'):
            return g
        while not self.at('>'):
            if self.tok.t == 'life':
                g.lifes.append(self.tok.v)
                self.i += 1
                if self.eat(':'):
                    while self.tok.t == 'life':
                        self.i += 1
                        self.eat('+')
            elif self.eat('const'):
                self.err('const generics unsupported')
            else:
                n = self.ident()
                g.params.append(n)
                if self.eat(':'):
                    g.bounds.append((N('TPath', self.tok.line, segs=[(n, [], [])]), self.bounds()))
                if self.eat('='):
                    self.type()
            if not self.eat(','):
                break
        self.expect('>')
        return g

    def where(self, g):
        if not self.eat('where'):
            return
        while not (self.at('{') or self.at(';')):
            if self.tok.t == 'life':
                self.i += 1
                self.expect(':')
                self.bounds()
            else:
                ty = self.type()
                self.expect(':')
                g.bounds.append((ty, self.bounds()))
            if not self.eat(','):
                break

    def bounds(self):
        out = []
        while True:
            if self.tok.t == 'life':
                self.i += 1
            else:
                paren = self.eat('(')
                self.eat('?')
                if self.eat('for'):
                    self.expect('<')
                    while not self.eat('>'):
                        self.i += 1
                out.append(self.path_type())
                if paren:
                    self.expect(')')
            if not self.eat('+'):
                return out

    def path_type(self):
        line = self.tok.line
        segs = []
        self.eat('::')
        while True:
            name = self.ident()
            args, assoc = [], []
            if self.at('::') and self.peek().v == '<':
                self.i += 1
            if self.at('<') or (self.tok.v in ('<<', '<=') and False):
                args, assoc = self.generic_args()
            elif self.at('(') and name in ('Fn', 'FnMut', 'FnOnce'):
                self.i += 1
                ps = []
                while not self.eat(')'):
                    ps.append(self.type())
                    if not self.eat(','):
                        self.expect(')')
                        break
                ret = self.type() if self.eat('->') else N('TTup', line, elems=[])
                args = [N('TTup', line, elems=ps), ret]
            segs.append((name, args, assoc))
            if not (self.at('::') and self.peek().t == 'id'):
                break
            self.i += 1
        return N('TPath', line, segs=segs)

    def generic_args(self):
        self.expect('<')
        args, assoc = [], []
        while not self.at('>') and not self.tok.v.startswith('>'):
            if self.tok.t == 'life':
                self.i += 1
            elif self.tok.t == 'id' and self.peek().v == '=' and self.peek().t == 'op':
                n = self.ident()
                self.i += 1
                assoc.append((n, self.type()))
            else:
                args.append(self.type())
            if not self.eat(','):
                break
        self.expect('>')
        return args, assoc

    def type(self):
        line = self.tok.line
        self.split_op('&') if self.tok.v == '&&' else None
        if self.eat('&'):
            life = None
            if self.tok.t == 'life':
                life = self.tok.v
                self.i += 1
            m = self.eat('mut')
            return N('TRef', line, mut=m, life=life, inner=self.type())
        if self.eat('*'):
            m = self.tok.v == 'mut'
            self.i += 1
            return N('TPtr', line, mut=m, inner=self.type())
        if self.eat('!'):
            return N('TNever', line)
        if self.eat('['):
            t = self.type()
            if self.eat(';'):
                n = self.expr()
                self.expect(']')
                return N('TArr', line, inner=t, size=n)
            self.expect(']')
            return N('TSlice', line, inner=t)
        if self.eat('('):
            el = []
            while not self.eat(')'):
                el.append(self.type())
                if not self.eat(','):
                    self.expect(')')
                    if len(el) == 1:
                        return el[0]
                    break
            return N('TTup', line, elems=el)
        if self.eat('dyn'):
            return N('TDyn', line, bounds=self.bounds())
        if self.eat('impl'):
            return N('TImpl', line, bounds=self.bounds())
        if self.eat('_'):
            return N('TInfer', line)
        if self.at('unsafe') or self.at('extern') or self.at('fn'):
            un = self.eat('unsafe')
            if self.eat('extern') and self.tok.t == 'str':
                self.i += 1
            self.expect('fn')
            self.expect('(')
            ps = []
            while not self.eat(')'):
                if self.tok.t == 'id' and self.peek().v == ':':
                    self.i += 2
                ps.append(self.type())
                if not self.eat(','):
                    self.expect(')')
                    break
            ret = self.type() if self.eat('->') else N('TTup', line, elems=[])
            return N('TFn', line, params=ps, ret=ret, unsafe=un)
        if self.at('<'):
            self.err('qualified path types unsupported')
        return self.path_type()

    def struct(self, vis, attrs):
        line = self.tok.line
        self.i += 1
        name = self.ident()
        g = self.generics()
        self.where(g)
        if self.eat(';'):
            return N('Struct', line, name=name, generics=g, kind='unit', fields=[], vis=vis, attrs=attrs)
        if self.at('('):
            f = self.tuple_fields()
            self.expect(';')
            return N('Struct', line, name=name, generics=g, kind='tuple', fields=f, vis=vis, attrs=attrs)
        return N('Struct', line, name=name, generics=g, kind='named', fields=self.named_fields(), vis=vis, attrs=attrs)

    def tuple_fields(self):
        self.expect('(')
        out = []
        while not self.eat(')'):
            self.attrs()
            v = 'pub' if self.eat('pub') else None
            out.append((str(len(out)), self.type(), v))
            if not self.eat(','):
                self.expect(')')
                break
        return out

    def named_fields(self):
        self.expect('{')
        out = []
        while not self.eat('}'):
            self.attrs()
            v = 'pub' if self.eat('pub') else None
            n = self.ident()
            self.expect(':')
            out.append((n, self.type(), v))
            if not self.eat(','):
                self.expect('}')
                break
        return out

    def enum(self, vis, attrs):
        line = self.tok.line
        self.i += 1
        name = self.ident()
        g = self.generics()
        self.expect('{')
        vs = []
        while not self.eat('}'):
            self.attrs()
            vl = self.tok.line
            n = self.ident()
            if self.at('('):
                vs.append((n, 'tuple', self.tuple_fields(), vl))
            elif self.at('{'):
                vs.append((n, 'named', self.named_fields(), vl))
            else:
                vs.append((n, 'unit', [], vl))
                if self.eat('='):
                    self.expr()
            if not self.eat(','):
                self.expect('}')
                break
        return N('Enum', line, name=name, generics=g, variants=vs, vis=vis, attrs=attrs)

    def fn(self, vis, attrs):
        line = self.tok.line
        const = self.eat('const')
        unsafe = self.eat('unsafe')
        if self.eat('extern') and self.tok.t == 'str':
            self.i += 1
        self.expect('fn')
        name = self.ident()
        g = self.generics()
        self.expect('(')
        params, selfp = [], None
        first = True
        while not self.eat(')'):
            self.attrs()
            if first:
                first = False
                save = self.i
                kind = None
                if self.eat('&'):
                    life = None
                    if self.tok.t == 'life':
                        life = self.tok.v
                        self.i += 1
                    m = self.eat('mut')
                    if self.at('self'):
                        self.i += 1
                        kind = ('ref', m, life)
                else:
                    m = self.eat('mut')
                    if self.at('self') and self.peek().v != '::':
                        self.i += 1
                        kind = ('val', m, None)
                if kind:
                    selfp = kind
                    if not self.eat(','):
                        self.expect(')')
                        break
                    continue
                self.i = save
            pat = self.pattern()
            self.expect(':')
            params.append((pat, self.type()))
            if not self.eat(','):
                self.expect(')')
                break
        ret = self.type() if self.eat('->') else None
        self.where(g)
        body = None
        if not self.eat(';'):
            body = self.block()
        return N('Fn', line, name=name, generics=g, selfp=selfp, params=params, ret=ret, body=body, vis=vis, attrs=attrs, unsafe=unsafe, const=const, extern=False)

    def pattern(self):
        line = self.tok.line
        self.eat('|')
        p = self.pattern1()
        if self.at('|'):
            alts = [p]
            while self.eat('|'):
                alts.append(self.pattern1())
            return N('POr', line, alts=alts)
        return p

    def pat_list(self, close):
        out = []
        while not self.eat(close):
            out.append(self.pattern())
            if not self.eat(','):
                self.expect(close)
                return out, False
        return out, True

    def literal(self):
        t = self.tok
        self.i += 1
        if t.t == 'int':
            m = re.match(r'(0x[0-9a-fA-F_]+?|0b[01_]+|0o[0-7_]+|[\d_]+)([ui](?:8|16|32|64|128|size))?$', t.v)
            return N('Lit', t.line, lt='int', v=int(m.group(1).replace('_', ''), 0) if not m.group(1).replace('_', '').isdigit() else int(m.group(1).replace('_', '')), suffix=m.group(2))
        if t.t == 'float':
            m = re.match(r'(.*?)(f32|f64)?$', t.v)
            return N('Lit', t.line, lt='float', v=float(m.group(1).replace('_', '')), suffix=m.group(2))
        if t.t == 'str':
            return N('Lit', t.line, lt='str', v=unescape(t.v[1:-1]), suffix=None)
        if t.t == 'rawstr':
            b = t.v.startswith('b')
            s = t.v[2 if b else 1:]
            h = len(s) - len(s.lstrip('#'))
            return N('Lit', t.line, lt='bstr' if b else 'str', v=s[h + 1:len(s) - h - 1], suffix=None)
        if t.t == 'bytestr':
            return N('Lit', t.line, lt='bstr', v=unescape(t.v[2:-1]), suffix=None)
        if t.t == 'char':
            return N('Lit', t.line, lt='char', v=unescape(t.v[1:-1]), suffix=None)
        if t.t == 'bytechar':
            return N('Lit', t.line, lt='int', v=ord(unescape(t.v[2:-1])), suffix='u8')
        if t.v in ('true', 'false'):
            return N('Lit', t.line, lt='bool', v=t.v == 'true', suffix=None)
        self.i -= 1
        self.err('expected literal')

    def is_literal(self):
        t = self.tok
        return t.t in ('int', 'float', 'str', 'rawstr', 'bytestr', 'char', 'bytechar') or (t.t == 'id' and t.v in ('true', 'false'))

    def pattern1(self):
        line = self.tok.line
        if self.tok.v == '&&':
            self.split_op('&')
        if self.eat('_'):
            return N('PWild', line)
        if self.eat('..'):
            return N('PRest', line)
        if self.eat('&'):
            m = self.eat('mut')
            return N('PRef', line, mut=m, inner=self.pattern1())
        if self.eat('('):
            el, trailing = self.pat_list(')')
            if len(el) == 1 and not trailing:
                return el[0]
            return N('PTup', line, elems=el)
        if self.eat('['):
            el, _ = self.pat_list(']')
            return N('PSlice', line, elems=el)
        if self.is_literal() or self.at('-'):
            neg = self.eat('-')
            lit = self.literal()
            if neg:
                lit.v = -lit.v
            if self.at('..=') or self.at('..'):
                incl = self.tok.v == '..='
                self.i += 1
                hi = self.literal() if self.is_literal() else None
                return N('PRange', line, lo=lit, hi=hi, incl=incl)
            return N('PLit', line, lit=lit)
        byref = self.eat('ref')
        mut = self.eat('mut')
        name = self.ident()
        if byref or mut or not (self.at('::') or self.at('(') or self.at('{') or self.at('!')):
            sub = self.pattern1() if self.eat('@') else None
            if name[0].isupper() and not (byref or mut):
                return N('PPath', line, path=N('Path', line, segs=[(name, None)]))
            return N('PIdent', line, name=name, mut=mut, byref=byref, sub=sub)
        self.i -= 1
        path = self.path_expr()
        if self.eat('('):
            el, _ = self.pat_list(')')
            return N('PTupleStruct', line, path=path, elems=el)
        if self.eat('{'):
            fs, rest = [], False
            while not self.eat('}'):
                if self.eat('..'):
                    rest = True
                    self.expect('}')
                    break
                fl = self.tok.line
                r = self.eat('ref')
                m = self.eat('mut')
                n = self.ident()
                if not (r or m) and self.eat(':'):
                    fs.append((n, self.pattern()))
                else:
                    fs.append((n, N('PIdent', fl, name=n, mut=m, byref=r, sub=None)))
                if not self.eat(','):
                    self.expect('}')
                    break
            return N('PStruct', line, path=path, fields=fs, rest=rest)
        return N('PPath', line, path=path)

    def path_expr(self):
        line = self.tok.line
        segs = []
        self.eat('::')
        while True:
            n = self.ident()
            targs = None
            if self.at('::') and self.peek().v == '<':
                self.i += 1
                targs, _ = self.generic_args()
            segs.append((n, targs))
            if not (self.at('::') and self.peek().t == 'id'):
                break
            self.i += 1
        return N('Path', line, segs=segs)

    def block(self):
        line = self.tok.line
        self.expect('{')
        stmts, tail = [], None
        while not self.eat('}'):
            if self.eat(';'):
                continue
            sl = self.tok.line
            attrs = self.attrs()
            if self.at('let'):
                self.i += 1
                pat = self.pattern()
                ty = self.type() if self.eat(':') else None
                init = self.expr() if self.eat('=') else None
                els = self.block() if self.eat('else') else None
                self.expect(';')
                stmts.append(N('Let', sl, pat=pat, ty=ty, init=init, els=els))
                continue
            if self.tok.v in ('fn', 'struct', 'enum', 'use', 'const', 'static', 'impl', 'trait', 'type', 'mod') and self.tok.t == 'id':
                stmts.append(N('ItemStmt', sl, items=self.item()))
                continue
            e = self.expr(stmt=True)
            if self.eat(';'):
                stmts.append(N('Expr', sl, e=e, semi=True))
            elif self.at('}'):
                tail = e
            elif e.k in ('If', 'Match', 'While', 'Loop', 'For', 'Block', 'Unsafe', 'IfLet') or (e.k == 'Macro' and getattr(e, 'brace', False)):
                stmts.append(N('Expr', sl, e=e, semi=False))
            else:
                self.err('expected ; or }')
        return N('Block', line, stmts=stmts, tail=tail)

    BIN = [('||',), ('&&',), ('==', '!=', '<', '>', '<=', '>='), ('|',), ('^',), ('&',), ('<<', '>>'), ('+', '-'), ('*', '/', '%')]
    ASSIGN = {'=', '+=', '-=', '*=', '/=', '%=', '^=', '|=', '&=', '<<=', '>>='}

    def expr(self, nostruct=False, stmt=False):
        old = getattr(self, 'ns', False)
        self.ns = nostruct
        try:
            return self.assign(stmt)
        finally:
            self.ns = old

    def assign(self, stmt=False):
        line = self.tok.line
        lhs = self.range_expr(stmt)
        if stmt and getattr(lhs, 'stmtlike', False):
            return lhs
        if self.tok.t == 'op' and self.tok.v in self.ASSIGN:
            op = self.tok.v
            self.i += 1
            rhs = self.assign()
            return N('Assign', line, op=op, lhs=lhs, rhs=rhs)
        return lhs

    def range_end(self):
        t = self.tok
        return not (t.t == 'eof' or (t.t == 'op' and t.v in (')', ']', '}', ',', ';', '=>')) or (self.ns and t.v == '{'))

    def range_expr(self, stmt=False):
        line = self.tok.line
        if self.at('..') or self.at('..='):
            incl = self.tok.v == '..='
            self.i += 1
            hi = self.binary(0) if self.range_end() else None
            return N('Range', line, lo=None, hi=hi, incl=incl)
        lo = self.binary(0, stmt)
        if stmt and getattr(lo, 'stmtlike', False):
            return lo
        if self.at('..') or self.at('..='):
            incl = self.tok.v == '..='
            self.i += 1
            hi = self.binary(0) if self.range_end() else None
            return N('Range', line, lo=lo, hi=hi, incl=incl)
        return lo

    def binary(self, lvl, stmt=False):
        if lvl == len(self.BIN):
            return self.cast(stmt)
        line = self.tok.line
        lhs = self.binary(lvl + 1, stmt)
        if stmt and getattr(lhs, 'stmtlike', False):
            return lhs
        while self.tok.t == 'op' and self.tok.v in self.BIN[lvl]:
            op = self.tok.v
            self.i += 1
            rhs = self.binary(lvl + 1)
            if lvl == 2 and lhs.k == 'Bin' and lhs.op in self.BIN[2] and not getattr(lhs, 'paren', False):
                self.err('chained comparison')
            lhs = N('Bin', line, op=op, l=lhs, r=rhs)
        return lhs

    def cast(self, stmt=False):
        line = self.tok.line
        e = self.unary(stmt)
        if stmt and getattr(e, 'stmtlike', False):
            return e
        while self.eat('as'):
            e = N('Cast', line, e=e, ty=self.type())
        return e

    def unary(self, stmt=False):
        line = self.tok.line
        if self.tok.v == '&&' and self.tok.t == 'op':
            self.split_op('&')
        if self.eat('&'):
            m = self.eat('mut')
            return N('Ref', line, mut=m, e=self.unary())
        if self.eat('*'):
            return N('Deref', line, e=self.unary())
        if self.eat('-'):
            return N('Neg', line, e=self.unary())
        if self.eat('!'):
            return N('Not', line, e=self.unary())
        return self.postfix(stmt)

    def args(self, close=')'):
        old = self.ns
        self.ns = False
        out = []
        while not self.eat(close):
            out.append(self.expr())
            if not self.eat(','):
                self.expect(close)
                break
        self.ns = old
        return out

    def postfix(self, stmt=False):
        e = self.primary()
        if stmt and e.k in ('If', 'Match', 'While', 'Loop', 'For', 'Block', 'Unsafe'):
            if not (self.at('.') or self.at('?')):
                e.stmtlike = True
                return e
        while True:
            line = self.tok.line
            if self.eat('?'):
                e = N('Try', line, e=e)
            elif self.at('(') :
                self.i += 1
                e = N('Call', line, f=e, args=self.args())
            elif self.at('['):
                self.i += 1
                old, self.ns = self.ns, False
                ix = self.expr()
                self.ns = old
                self.expect(']')
                e = N('Index', line, e=e, ix=ix)
            elif self.at('.'):
                self.i += 1
                if self.tok.t == 'int':
                    e = N('Field', line, e=e, name=self.tok.v)
                    self.i += 1
                    continue
                if self.tok.t == 'float':
                    a, b = self.tok.v.split('.')
                    self.i += 1
                    e = N('Field', line, e=N('Field', line, e=e, name=a), name=b)
                    continue
                name = self.ident()
                targs = None
                if self.at('::'):
                    self.i += 1
                    targs, _ = self.generic_args()
                if self.eat('('):
                    e = N('MCall', line, e=e, name=name, targs=targs, args=self.args())
                else:
                    e = N('Field', line, e=e, name=name)
            else:
                return e

    def cond(self):
        line = self.tok.line
        if self.at('let'):
            self.i += 1
            pat = self.pattern()
            self.expect('=')
            old, self.ns = self.ns, True
            e = self.binary(2)
            self.ns = old
            return N('LetCond', line, pat=pat, e=e)
        return self.expr(nostruct=True)

    def primary(self):
        t = self.tok
        line = t.line
        if self.is_literal():
            return self.literal()
        if t.t == 'life' and self.peek().v == ':':
            label = t.v
            self.i += 2
            e = self.primary()
            e.label = label
            return e
        if t.t == 'op':
            if self.eat('('):
                old, self.ns = self.ns, False
                el, trailing = [], False
                while not self.eat(')'):
                    el.append(self.expr())
                    trailing = self.eat(',')
                    if not trailing:
                        self.expect(')')
                        break
                self.ns = old
                if len(el) == 1 and not trailing:
                    el[0].paren = True
                    return N('Paren', line, e=el[0])
                return N('Tuple', line, elems=el)
            if self.eat('['):
                old, self.ns = self.ns, False
                if self.eat(']'):
                    self.ns = old
                    return N('Array', line, elems=[])
                first = self.expr()
                if self.eat(';'):
                    n = self.expr()
                    self.expect(']')
                    self.ns = old
                    return N('Repeat', line, e=first, n=n)
                el = [first]
                while self.eat(','):
                    if self.at(']'):
                        break
                    el.append(self.expr())
                self.expect(']')
                self.ns = old
                return N('Array', line, elems=el)
            if self.at('{'):
                return self.block()
            if self.at('|') or self.at('||'):
                return self.closure(False)
            self.err('expected expression')
        v = t.v
        if v == 'move':
            self.i += 1
            return self.closure(True)
        if v == 'unsafe':
            self.i += 1
            b = self.block()
            return N('Unsafe', line, body=b)
        if v == 'if':
            self.i += 1
            c = self.cond()
            th = self.block()
            el = None
            if self.eat('else'):
                el = self.primary() if self.at('if') else self.block()
            return N('If', line, cond=c, then=th, els=el)
        if v == 'while':
            self.i += 1
            c = self.cond()
            return N('While', line, cond=c, body=self.block(), label=None)
        if v == 'loop':
            self.i += 1
            return N('Loop', line, body=self.block(), label=None)
        if v == 'for':
            self.i += 1
            pat = self.pattern()
            self.expect('in')
            it = self.expr(nostruct=True)
            return N('For', line, pat=pat, it=it, body=self.block(), label=None)
        if v == 'match':
            self.i += 1
            s = self.expr(nostruct=True)
            self.expect('{')
            old, self.ns = self.ns, False
            arms = []
            while not self.eat('}'):
                al = self.tok.line
                self.attrs()
                pat = self.pattern()
                guard = self.expr() if self.eat('if') else None
                self.expect('=>')
                body = self.expr(stmt=True)
                arms.append(N('Arm', al, pat=pat, guard=guard, body=body))
                if not self.eat(','):
                    if self.at('}'):
                        continue
                    if body.k not in ('Block', 'Unsafe', 'If', 'Match', 'Loop', 'For', 'While'):
                        self.err('expected , after match arm')
            self.ns = old
            return N('Match', line, e=s, arms=arms)
        if v in ('return', 'break', 'continue'):
            self.i += 1
            label = None
            if v != 'return' and self.tok.t == 'life':
                label = self.tok.v
                self.i += 1
            e = None
            if v != 'continue' and self.range_end():
                e = self.expr()
            return N({'return': 'Return', 'break': 'Break', 'continue': 'Continue'}[v], line, e=e, label=label)
        if self.peek().v == '!' and self.peek(2).v in OPEN and t.t == 'id' and not self.peek().sp:
            return self.macro()
        path = self.path_expr()
        if self.at('{') and not self.ns and path.segs[-1][0][0].isupper():
            self.i += 1
            fs, base = [], None
            while not self.eat('}'):
                if self.eat('..'):
                    base = self.expr()
                    self.expect('}')
                    break
                fl = self.tok.line
                n = self.ident() if self.tok.t == 'id' else str(self.literal().v)
                if self.eat(':'):
                    fs.append((n, self.expr()))
                else:
                    fs.append((n, N('Path', fl, segs=[(n, None)])))
                if not self.eat(','):
                    self.expect('}')
                    break
            return N('StructLit', line, path=path, fields=fs, base=base)
        return path

    def closure(self, move):
        line = self.tok.line
        params = []
        if not self.eat('||'):
            self.expect('|')
            while not self.eat('|'):
                p = self.pattern1()
                ty = self.type() if self.eat(':') else None
                params.append((p, ty))
                if not self.eat(','):
                    self.expect('|')
                    break
        ret = None
        if self.eat('->'):
            ret = self.type()
            body = self.block()
        else:
            old, self.ns = self.ns, False
            body = self.assign()
            self.ns = old
        return N('Closure', line, params=params, ret=ret, body=body, move=move)

    def macro(self):
        line = self.tok.line
        name = self.ident()
        self.expect('!')
        brace = self.tok.v == '{'
        toks = self.group()
        sub = Parser(toks, self.name, self.macros)
        n = N('Macro', line, name=name, brace=brace)
        if name in FMT_MACROS:
            n.dest = None
            if name in ('write', 'writeln'):
                n.dest = sub.expr()
                sub.eat(',')
            n.fmt, n.args = sub.format_args()
        elif name == 'vec':
            n.elems, n.repeat = [], None
            if toks:
                first = sub.expr()
                if sub.eat(';'):
                    n.elems, n.repeat = [first], sub.expr()
                else:
                    n.elems = [first]
                    while sub.eat(','):
                        if sub.tok.t == 'eof':
                            break
                        n.elems.append(sub.expr())
        elif name in ('assert', 'assert_eq', 'assert_ne', 'debug_assert'):
            cnt = 1 if name in ('assert', 'debug_assert') else 2
            n.vals = []
            for _ in range(cnt):
                n.vals.append(sub.expr())
                sub.eat(',')
            n.fmt, n.args = (None, []) if sub.tok.t == 'eof' else sub.format_args()
        elif name == 'matches':
            n.e = sub.expr()
            sub.expect(',')
            n.pat = sub.pattern()
            n.guard = sub.expr() if sub.eat('if') else None
            sub.eat(',')
        elif name in ('include_str', 'env', 'concat', 'stringify'):
            n.args = [sub.literal()]
        else:
            self.err(f'unknown macro {name}')
        if sub.tok.t != 'eof':
            sub.err('unexpected macro tokens')
        return n

    def format_args(self):
        if self.tok.t == 'eof':
            return N('Lit', 0, lt='str', v='', suffix=None), []
        if self.tok.t == 'id' and self.tok.v == 'concat':
            self.err('concat in format unsupported')
        fmt = self.literal()
        if fmt.lt != 'str':
            self.err('format string must be literal')
        args = []
        while self.eat(','):
            if self.tok.t == 'eof':
                break
            if self.tok.t == 'id' and self.peek().v == '=' and self.peek().t == 'op':
                n = self.ident()
                self.i += 1
                args.append((n, self.expr()))
            else:
                args.append((None, self.expr()))
        return fmt, args


def parse_macro_rules(toks, name):
    p = Parser(toks, name)
    rules = []
    while p.tok.t != 'eof':
        matcher = parse_matcher(p.group())
        p.expect('=>')
        body = parse_matcher(p.group())
        p.eat(';')
        rules.append((matcher, body))
    return rules


def parse_matcher(toks):
    out, i = [], 0
    while i < len(toks):
        t = toks[i]
        if t.v == '$' and t.t == 'op':
            n = toks[i + 1]
            if n.v == '(' and n.t == 'op':
                depth, j = 0, i + 1
                while True:
                    if toks[j].t == 'op' and toks[j].v in '([{':
                        depth += 1
                    elif toks[j].t == 'op' and toks[j].v in ')]}':
                        depth -= 1
                        if depth == 0:
                            break
                    j += 1
                inner = parse_matcher(toks[i + 2:j])
                j += 1
                sep = None
                if toks[j].v not in ('+', '*', '?'):
                    sep = toks[j]
                    j += 1
                out.append(('rep', inner, sep, toks[j].v))
                i = j + 1
                continue
            if i + 3 < len(toks) and toks[i + 2].v == ':' and toks[i + 3].v in ('ident', 'literal', 'expr', 'ty', 'tt'):
                out.append(('var', n.v, toks[i + 3].v))
                i += 4
                continue
            out.append(('var', n.v, None))
            i += 2
            continue
        out.append(('tok', t))
        i += 1
    return out


def match_macro(m, toks, i, binds):
    for e in m:
        if e[0] == 'tok':
            if i >= len(toks) or toks[i].v != e[1].v:
                return None
            i += 1
        elif e[0] == 'var':
            if i >= len(toks):
                return None
            t = toks[i]
            if e[2] == 'ident' and t.t != 'id':
                return None
            if e[2] == 'literal' and t.t not in ('str', 'int', 'float', 'char'):
                return None
            if e[2] in ('expr', 'ty'):
                raise RustError('macro fragment unsupported')
            binds[e[1]] = [t]
            i += 1
        else:
            _, inner, sep, op = e
            reps = []
            while True:
                j = i
                if reps and sep is not None:
                    if j >= len(toks) or toks[j].v != sep.v:
                        break
                    j += 1
                b = {}
                r = match_macro(inner, toks, j, b)
                if r is None or r == i:
                    break
                reps.append(b)
                i = r
                if op == '?':
                    break
            if op == '+' and not reps:
                return None
            for v in macro_vars(inner):
                binds[v] = ('rep', [b[v] for b in reps])
    return i


def macro_vars(m):
    out = []
    for e in m:
        if e[0] == 'var':
            out.append(e[1])
        elif e[0] == 'rep':
            out += macro_vars(e[1])
    return out


def transcribe(body, binds):
    out = []
    for e in body:
        if e[0] == 'tok':
            out.append(e[1])
        elif e[0] == 'var':
            if e[1] not in binds:
                raise RustError(f'unbound macro variable ${e[1]}')
            v = binds[e[1]]
            if isinstance(v, tuple):
                raise RustError(f'macro variable ${e[1]} still repeating')
            out += v
        else:
            _, inner, sep, op = e
            names = [v for v in macro_vars(inner) if isinstance(binds.get(v), tuple)]
            if not names:
                raise RustError('macro repetition without repeating variable')
            n = len(binds[names[0]][1])
            for i in range(n):
                if i and sep is not None:
                    out.append(sep)
                b = dict(binds)
                for v in names:
                    b[v] = binds[v][1][i]
                out += transcribe(inner, b)
    return out


def expand(rules, toks, name, mname):
    for m, body in rules:
        b = {}
        r = match_macro(m, toks, 0, b)
        if r == len(toks):
            return [Tok(t.t, t.v, t.line, t.sp) for t in transcribe(body, b)]
    raise RustError(f'{name}: no rule of macro {mname} matches')


def parse_file(path, macros=None):
    src = open(path, encoding='utf-8').read()
    return Parser(lex(src, path), path, macros).file()
