// Sample source for tests/robustness.rs: TSX (components, JSX elements); Größe, 日本語, 😀.
import React, { useState } from 'react';
import type { Props } from './types';

/** A panel */
export class Panel extends React.Component<Props> {
  render() {
    return (
      <Layout title="ü">
        <Header />
        {this.props.items.map((i) => <Row key={i.id} item={i} onClick={() => this.select(i)} />)}
        <div className="x">text — 😀</div>
      </Layout>
    );
  }
  select(i: Item) {
    this.setState({ i });
  }
}

export const Row = ({ item, onClick }: { item: Item; onClick: () => void }) => {
  const [open, setOpen] = useState(false);
  return <li onClick={onClick}>{open ? <Detail item={item} /> : item.name}</li>;
};

export default function App(): JSX.Element {
  return <Panel items={[]} />;
}
