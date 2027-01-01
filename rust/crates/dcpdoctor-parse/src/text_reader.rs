use quick_xml::NsReader;
use quick_xml::events::{BytesText, Event};
use quick_xml::name::{QName, ResolveResult};

pub struct TextReader<'a> {
    reader: NsReader<&'a [u8]>,
    event_after_text: Option<quick_xml::Result<Event<'a>>>,
}

impl<'a> TextReader<'a> {
    pub fn new(xml: &'a str) -> Self {
        Self {
            reader: NsReader::from_str(xml),
            event_after_text: None,
        }
    }

    pub fn read_event(&mut self) -> quick_xml::Result<Event<'a>> {
        // quick-xml ends a text event at every &reference; and gives the reference as its own event
        let mut escaped = String::new();
        loop {
            let event = match self.event_after_text.take() {
                Some(event) => event,
                None => self.reader.read_event(),
            };
            match event {
                Ok(Event::Text(text)) => escaped.push_str(&text.decode()?),
                Ok(Event::GeneralRef(reference)) => {
                    escaped.push('&');
                    escaped.push_str(&reference.decode()?);
                    escaped.push(';');
                }
                event if escaped.is_empty() => return event,
                event => {
                    self.event_after_text = Some(event);
                    return Ok(Event::Text(BytesText::from_escaped(escaped)));
                }
            }
        }
    }

    pub(crate) fn resolve_element(&self, name: QName) -> ResolveResult<'_> {
        self.reader.resolver().resolve_element(name).0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_with_references_is_one_event() {
        let xml = "<a>Tom &amp; Jerry&apos;s &#39;cut&#x27;<b/>tail</a>";
        let mut reader = TextReader::new(xml);
        let mut seen = Vec::new();
        loop {
            match reader.read_event().unwrap() {
                Event::Text(text) => seen.push(crate::text_of(&text)),
                Event::Empty(_) => seen.push("<b/>".to_string()),
                Event::Eof => break,
                _ => {}
            }
        }
        assert_eq!(seen, ["Tom & Jerry's 'cut'", "<b/>", "tail"]);
    }
}
