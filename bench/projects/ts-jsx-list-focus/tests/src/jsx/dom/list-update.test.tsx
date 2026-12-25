/** @jsxImportSource ../ */
// A list in front of a sibling. The second and third test are based on the project's own.
import { JSDOM } from 'jsdom'
import { useState } from '../hooks'
import { render } from '.'

describe('update of a list that is followed by a sibling', () => {
  let dom: JSDOM
  let root: HTMLElement

  beforeEach(() => {
    dom = new JSDOM('<html><body><div id="root"></div></body></html>', {
      runScripts: 'dangerously',
    })
    global.document = dom.window.document
    global.HTMLElement = dom.window.HTMLElement
    global.SVGElement = dom.window.SVGElement
    global.Text = dom.window.Text
    global.DOMException = dom.window.DOMException
    root = document.getElementById('root') as HTMLElement
  })

  const show = (first: string[]) => {
    let setItems: (items: string[]) => void = () => {}
    const List = () => {
      const [items, set] = useState(first)
      setItems = set
      return (
        <>
          {items.map((item) => (
            <button key={item}>{item}</button>
          ))}
        </>
      )
    }
    render(
      <p>
        <List />
        <span>]</span>
      </p>,
      root
    )
    return async (items: string[]) => {
      setItems(items)
      await Promise.resolve()
      expect(root.textContent).toBe(items.join('') + ']')
    }
  }

  it('keeps the focus when an item is added', async () => {
    const update = show(['a', 'b'])
    const b = root.querySelectorAll('button')[1]
    b.focus()
    expect(document.activeElement).toBe(b)
    await update(['a', 'b', 'c'])
    expect(document.activeElement).toBe(b)
  })

  it('does not take out the items that stay', async () => {
    const update = show(['a', 'b'])
    const removed: string[] = []
    const observer = new dom.window.MutationObserver((records) => {
      records.forEach((r) => r.removedNodes.forEach((n) => removed.push(n.textContent ?? '')))
    })
    observer.observe(root, { childList: true, subtree: true })
    await update(['a', 'b', 'c'])
    await update(['a', 'b', 'c', 'd', 'e'])
    await new Promise((done) => setTimeout(done, 0))
    expect(removed).toEqual([])
  })

  it('keeps the items in order and before the sibling', async () => {
    const update = show([...'gdeafb'])
    await update([...'feagdb'])
    await update([...'bdgaef'])
    await update([...'xbdgaef'])
    await update([...'fe'])
    await update([...'efab'])
    await update([])
    await update([...'ab'])
  })
})
