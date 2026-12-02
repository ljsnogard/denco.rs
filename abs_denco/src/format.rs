pub trait TrFormat {}

#[derive(Clone, Copy, Debug, Default)]
pub struct Json;

#[derive(Clone, Copy, Debug, Default)]
pub struct MessagePack;

#[derive(Clone, Copy, Debug, Default)]
pub struct Toml;

#[derive(Clone, Copy, Debug, Default)]
pub struct Yaml;

#[derive(Clone, Copy, Debug, Default)]
pub struct Postcard;

impl TrFormat for Json {}
impl TrFormat for MessagePack {}
impl TrFormat for Toml {}
impl TrFormat for Yaml {}
impl TrFormat for Postcard {}
